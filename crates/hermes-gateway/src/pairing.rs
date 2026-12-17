//! DM pairing store (upstream `gateway/pairing.py`): one-time codes for unknown users, approved
//! user lists, rate limits, lockout and decline dedupe. Files and the `.lock` flock are shared
//! byte-compatibly with a Python gateway on the same home.

use hermes_core::now;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Unambiguous code alphabet.
pub const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const CODE_LENGTH: usize = 8;
pub const CODE_TTL_SECONDS: f64 = 3600.0;
pub const RATE_LIMIT_SECONDS: f64 = 600.0;
pub const LOCKOUT_SECONDS: f64 = 3600.0;
pub const MAX_PENDING_PER_PLATFORM: usize = 3;
pub const MAX_FAILED_ATTEMPTS: i64 = 5;
pub const DECLINE_DEDUPE_SECONDS: f64 = 24.0 * 3600.0;

/// `platforms/pairing`, or the legacy `pairing` dir when it has content.
pub fn pairing_dir(home: &Path) -> PathBuf {
    let old = home.join("pairing");
    if std::fs::read_dir(&old).is_ok_and(|mut rd| rd.next().is_some()) {
        old
    } else {
        home.join("platforms").join("pairing")
    }
}

/// Allowlist env var mirrored on approve/revoke.
pub fn allowlist_env(platform: &str) -> Option<&'static str> {
    match platform {
        "telegram" => Some("TELEGRAM_ALLOWED_USERS"),
        "discord" => Some("DISCORD_ALLOWED_USERS"),
        "mattermost" => Some("MATTERMOST_ALLOWED_USERS"),
        "slack" => Some("SLACK_ALLOWED_USERS"),
        _ => None,
    }
}

fn load(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(s.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(path: &Path, data: &Map<String, Value>) -> io::Result<()> {
    let body =
        serde_json::to_string_pretty(&Value::Object(data.clone())).map_err(io::Error::other)?;
    hermes_core::fsutil::atomic_write(
        path,
        body.as_bytes(),
        hermes_core::fsutil::Mode::Force(0o600),
    )
}

fn created_at(v: &Value) -> Option<f64> {
    v.get("created_at").and_then(Value::as_f64)
}

fn rand_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("os rng");
    b
}

fn hash_code(code: &str, salt: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(salt);
    h.update(code.as_bytes());
    hermes_core::hex(&h.finalize())
}

/// One pending request as listed (codes are never returned).
#[derive(Clone, Debug, PartialEq)]
pub struct PendingRequest {
    pub platform: String,
    pub request_id: String,
    pub user_id: String,
    pub user_name: String,
    pub age_minutes: i64,
}

/// The pairing store of one home.
pub struct PairingStore {
    dir: PathBuf,
    home: PathBuf,
}

impl PairingStore {
    /// Open (and create) the store for `home`.
    pub fn open(home: &Path) -> io::Result<Self> {
        let dir = pairing_dir(home);
        std::fs::create_dir_all(&dir)?;
        Ok(PairingStore {
            dir,
            home: home.to_path_buf(),
        })
    }

    fn pending_path(&self, p: &str) -> PathBuf {
        self.dir.join(format!("{p}-pending.json"))
    }
    fn approved_path(&self, p: &str) -> PathBuf {
        self.dir.join(format!("{p}-approved.json"))
    }
    fn limits_path(&self) -> PathBuf {
        self.dir.join("_rate_limits.json")
    }
    fn declined_path(&self) -> PathBuf {
        self.dir.join("_declined.json")
    }

    fn locked(&self) -> io::Result<hermes_core::fsutil::FileLock> {
        hermes_core::fsutil::lock_exclusive(
            &self.dir.join(".lock"),
            Duration::from_secs(10),
            &format!(
                "Timed out waiting for the pairing store lock ({})",
                self.dir.display()
            ),
        )
    }

    fn cleanup_expired(&self, platform: &str) -> io::Result<()> {
        let path = self.pending_path(platform);
        let pending = load(&path);
        let n = now();
        let live: Map<String, Value> = pending
            .iter()
            .filter(|(_, v)| created_at(v).is_some_and(|c| n - c <= CODE_TTL_SECONDS))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if live.len() != pending.len() {
            save(&path, &live)?;
        }
        Ok(())
    }

    /// Whether `user_id` is approved on `platform`.
    pub fn is_approved(&self, platform: &str, user_id: &str) -> bool {
        let uid = user_id.trim();
        !uid.is_empty() && load(&self.approved_path(platform)).contains_key(uid)
    }

    /// Approved users (all platforms when `None`).
    pub fn list_approved(&self, platform: Option<&str>) -> Vec<Value> {
        self.platforms(platform, "approved")
            .into_iter()
            .flat_map(|p| {
                load(&self.approved_path(&p))
                    .into_iter()
                    .map(move |(uid, info)| {
                        let mut m = Map::from_iter([
                            ("platform".to_string(), json!(p)),
                            ("user_id".to_string(), json!(uid)),
                        ]);
                        if let Value::Object(i) = info {
                            m.extend(i);
                        }
                        Value::Object(m)
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn platforms(&self, platform: Option<&str>, suffix: &str) -> Vec<String> {
        if let Some(p) = platform {
            return vec![p.to_string()];
        }
        let tail = format!("-{suffix}.json");
        let mut v: Vec<String> = std::fs::read_dir(&self.dir)
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        e.file_name()
                            .to_str()
                            .and_then(|n| n.strip_suffix(&tail))
                            .map(str::to_string)
                    })
                    .filter(|p| !p.starts_with('_'))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    fn limits(&self) -> Map<String, Value> {
        load(&self.limits_path())
    }

    fn is_rate_limited(&self, platform: &str, user_id: &str) -> bool {
        let t = self
            .limits()
            .get(&format!("{platform}:{}", user_id.trim()))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        now() - t < RATE_LIMIT_SECONDS
    }

    /// Platform locked out after too many failed approvals.
    pub fn is_locked_out(&self, platform: &str) -> bool {
        now()
            < self
                .limits()
                .get(&format!("_lockout:{platform}"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
    }

    fn record_failed_attempt(&self, platform: &str) -> io::Result<()> {
        let mut l = self.limits();
        let key = format!("_failures:{platform}");
        let fails = l.get(&key).and_then(Value::as_i64).unwrap_or(0) + 1;
        l.insert(key.clone(), json!(fails));
        if fails >= MAX_FAILED_ATTEMPTS {
            l.insert(
                format!("_lockout:{platform}"),
                json!(now() + LOCKOUT_SECONDS),
            );
            l.insert(key, json!(0));
            println!(
                "[pairing] Platform {platform} locked out for {LOCKOUT_SECONDS:.0}s after {MAX_FAILED_ATTEMPTS} failed attempts"
            );
        }
        save(&self.limits_path(), &l)
    }

    /// New pairing code for an unknown user; `None` when rate-limited, full or locked out.
    pub fn generate_code(
        &self,
        platform: &str,
        user_id: &str,
        user_name: &str,
    ) -> io::Result<Option<String>> {
        let _g = self.locked()?;
        self.cleanup_expired(platform)?;
        if self.is_locked_out(platform) || self.is_rate_limited(platform, user_id) {
            return Ok(None);
        }
        let path = self.pending_path(platform);
        let mut pending = load(&path);
        if pending.len() >= MAX_PENDING_PER_PLATFORM {
            return Ok(None);
        }
        let code: String = rand_bytes::<CODE_LENGTH>()
            .iter()
            .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
            .collect();
        let salt = rand_bytes::<16>();
        pending.insert(
            hermes_core::hex(&rand_bytes::<8>()),
            json!({"hash": hash_code(&code, &salt), "salt": hermes_core::hex(&salt), "user_id": user_id.trim(),
                "user_name": user_name, "created_at": now()}),
        );
        save(&path, &pending)?;
        let mut l = self.limits();
        l.insert(format!("{platform}:{}", user_id.trim()), json!(now()));
        save(&self.limits_path(), &l)?;
        Ok(Some(code))
    }

    fn finish(
        &self,
        platform: &str,
        mut pending: Map<String, Value>,
        key: &str,
    ) -> io::Result<Value> {
        let entry = pending.remove(key).unwrap_or_default();
        save(&self.pending_path(platform), &pending)?;
        let mut l = self.limits();
        let fk = format!("_failures:{platform}");
        if l.get(&fk).and_then(Value::as_i64).unwrap_or(0) != 0 {
            l.insert(fk, json!(0));
            save(&self.limits_path(), &l)?;
        }
        let uid = entry
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let name = entry
            .get("user_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut approved = load(&self.approved_path(platform));
        approved.insert(
            uid.clone(),
            json!({"user_name": name, "approved_at": now()}),
        );
        save(&self.approved_path(platform), &approved)?;
        self.sync_allowlist(platform, &uid, true);
        Ok(json!({"user_id": uid, "user_name": name}))
    }

    /// Approve by code (whitespace ignored); `None` when invalid/expired or locked out.
    pub fn approve_code(&self, platform: &str, code: &str) -> io::Result<Option<Value>> {
        let _g = self.locked()?;
        self.cleanup_expired(platform)?;
        let code: String = code.to_uppercase().split_whitespace().collect();
        if self.is_locked_out(platform) {
            return Ok(None);
        }
        let pending = load(&self.pending_path(platform));
        let hit = pending.iter().find_map(|(k, e)| {
            let salt = e.get("salt").and_then(Value::as_str)?;
            let h = e.get("hash").and_then(Value::as_str)?;
            let salt = (0..salt.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(salt.get(i..i + 2)?, 16).ok())
                .collect::<Option<Vec<u8>>>()?;
            hermes_core::secrets_match(&hash_code(&code, &salt), h).then(|| k.clone())
        });
        match hit {
            Some(k) => self.finish(platform, pending, &k).map(Some),
            None => {
                self.record_failed_attempt(platform)?;
                Ok(None)
            }
        }
    }

    /// 16 hex chars = a request id (codes are 8 uppercase chars).
    pub fn looks_like_request_id(value: &str) -> bool {
        let v = value.trim();
        v.len() == 16 && v.chars().all(|c| c.is_ascii_hexdigit())
    }

    /// Approve by request id (admin surfaces; not lockout-gated).
    pub fn approve_request(&self, platform: &str, request_id: &str) -> io::Result<Option<Value>> {
        let _g = self.locked()?;
        self.cleanup_expired(platform)?;
        let rid = request_id.trim().to_lowercase();
        if rid.is_empty() {
            return Ok(None);
        }
        let pending = load(&self.pending_path(platform));
        let key = pending
            .iter()
            .find(|(k, e)| {
                e.get("hash").is_some() && hermes_core::secrets_match(&k.to_lowercase(), &rid)
            })
            .map(|(k, _)| k.clone());
        match key {
            Some(k) => self.finish(platform, pending, &k).map(Some),
            None => Ok(None),
        }
    }

    /// Pending requests.
    pub fn list_pending(&self, platform: Option<&str>) -> io::Result<Vec<PendingRequest>> {
        let _g = self.locked()?;
        let mut out = Vec::new();
        for p in self.platforms(platform, "pending") {
            self.cleanup_expired(&p)?;
            for (id, info) in load(&self.pending_path(&p)) {
                let Some(c) = created_at(&info) else { continue };
                let modern = info.get("hash").is_some_and(Value::is_string)
                    && info.get("salt").is_some_and(Value::is_string);
                out.push(PendingRequest {
                    platform: p.clone(),
                    request_id: if modern { id } else { String::new() },
                    user_id: info
                        .get("user_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    user_name: info
                        .get("user_name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    age_minutes: ((now() - c) / 60.0) as i64,
                });
            }
        }
        Ok(out)
    }

    /// Clear pending requests; returns how many.
    pub fn clear_pending(&self, platform: Option<&str>) -> io::Result<usize> {
        let _g = self.locked()?;
        let mut n = 0;
        for p in self.platforms(platform, "pending") {
            n += load(&self.pending_path(&p)).len();
            save(&self.pending_path(&p), &Map::new())?;
        }
        Ok(n)
    }

    /// Revoke an approved user (and their pending codes).
    pub fn revoke(&self, platform: &str, user_id: &str) -> io::Result<bool> {
        let _g = self.locked()?;
        let uid = user_id.trim();
        let mut approved = load(&self.approved_path(platform));
        if approved.remove(uid).is_none() {
            return Ok(false);
        }
        let mut pending = load(&self.pending_path(platform));
        let before = pending.len();
        pending.retain(|_, e| e.get("user_id").and_then(Value::as_str) != Some(uid));
        if pending.len() != before {
            save(&self.pending_path(platform), &pending)?;
        }
        save(&self.approved_path(platform), &approved)?;
        self.sync_allowlist(platform, uid, false);
        Ok(true)
    }

    /// A polite decline was sent to this sender within the dedupe window.
    pub fn has_recent_decline(&self, platform: &str, user_id: &str) -> bool {
        load(&self.declined_path())
            .get(&format!("{platform}:{}", user_id.trim()))
            .and_then(Value::as_f64)
            .is_some_and(|t| now() - t < DECLINE_DEDUPE_SECONDS)
    }

    /// Stamp a decline (before sending, so failures cannot storm).
    pub fn record_decline(&self, platform: &str, user_id: &str) -> io::Result<()> {
        let _g = self.locked()?;
        let n = now();
        let mut stamps: Map<String, Value> = load(&self.declined_path())
            .into_iter()
            .filter(|(_, v)| v.as_f64().is_some_and(|t| n - t < DECLINE_DEDUPE_SECONDS))
            .collect();
        stamps.insert(format!("{platform}:{}", user_id.trim()), json!(n));
        save(&self.declined_path(), &stamps)
    }

    fn sync_allowlist(&self, platform: &str, uid: &str, add: bool) {
        let Some(env) = allowlist_env(platform) else {
            return;
        };
        let current = std::env::var(env)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                hermes_core::dotenv::read_file_raw(&hermes_core::config::env_path(&self.home))
                    .ok()?
                    .into_iter()
                    .find(|(k, _)| k == env)
                    .and_then(|(_, v)| v)
                    .filter(|v| !v.trim().is_empty())
            });
        let Some(current) = current else { return };
        let mut ids: Vec<String> = current
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if add {
            if ids.iter().any(|i| i == "*" || i == uid) {
                return;
            }
            ids.push(uid.to_string());
        } else {
            let before = ids.len();
            ids.retain(|i| i == "*" || i != uid);
            if ids.len() == before {
                return;
            }
        }
        let r = if ids.is_empty() {
            hermes_core::dotenv::remove_env_value(&self.home, env).map(|_| String::new())
        } else {
            hermes_core::dotenv::save_env_value(&self.home, env, &ids.join(","))
        };
        if let Err(e) = r {
            tracing::warn!("pairing: could not update {env}: {e}");
        }
    }
}

// ── request handlers shared by the dashboard and the API server ─────────────────────────
// Errors are `(http_status, message)`; each surface wraps them in its own error envelope.

/// A handler failure: HTTP status and human message.
pub type HandlerError = (u16, String);

fn open_store(home: &Path) -> Result<PairingStore, HandlerError> {
    PairingStore::open(home).map_err(|e| (500, e.to_string()))
}

fn body_str(body: &Map<String, Value>, key: &str) -> String {
    body.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// `GET /api/pairing`: `{"pending": [...], "approved": [...]}` (codes never listed).
pub fn list_json(home: &Path) -> Result<Value, HandlerError> {
    let store = open_store(home)?;
    let pending: Vec<Value> = store
        .list_pending(None)
        .unwrap_or_default()
        .into_iter()
        .map(|p| json!({"platform": p.platform, "user_id": p.user_id, "user_name": p.user_name, "request_id": p.request_id, "age_minutes": p.age_minutes}))
        .collect();
    Ok(json!({"pending": pending, "approved": store.list_approved(None)}))
}

/// `POST /api/pairing/approve {platform, code|request_id}` → `{"ok": true, "user": …}`;
/// 400 on missing fields, 429 while the platform is locked out, 404 for an unknown code.
pub fn approve(home: &Path, body: &Map<String, Value>) -> Result<Value, HandlerError> {
    let platform = body_str(body, "platform").to_lowercase();
    let target = body
        .get("request_id")
        .or_else(|| body.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if platform.is_empty() || target.is_empty() {
        return Err((
            400,
            "platform and request_id or code are required".to_string(),
        ));
    }
    let store = open_store(home)?;
    let by_request = body
        .get("request_id")
        .is_some_and(hermes_core::config::truthy)
        || PairingStore::looks_like_request_id(&target);
    let r = if by_request {
        store.approve_request(&platform, &target)
    } else {
        store.approve_code(&platform, &target.to_uppercase())
    };
    match r {
        Ok(Some(user)) => Ok(json!({"ok": true, "user": user})),
        Ok(None) if !by_request && store.is_locked_out(&platform) => Err((
            429,
            format!("Platform '{platform}' is locked out after too many failed approvals."),
        )),
        Ok(None) => Err((
            404,
            format!("Pairing request or code not found or expired for platform '{platform}'."),
        )),
        Err(e) => Err((500, e.to_string())),
    }
}

/// `POST /api/pairing/revoke {platform, user_id}` → `{"ok": true}`; 404 when not approved.
pub fn revoke(home: &Path, body: &Map<String, Value>) -> Result<Value, HandlerError> {
    let platform = body_str(body, "platform").to_lowercase();
    let user = body.get("user_id").and_then(Value::as_str).unwrap_or("");
    if platform.is_empty() || user.is_empty() {
        return Err((400, "platform and user_id are required".to_string()));
    }
    match open_store(home)?.revoke(&platform, user) {
        Ok(true) => Ok(json!({"ok": true})),
        Ok(false) => Err((
            404,
            format!("User {user} not found in approved list for {platform}."),
        )),
        Err(e) => Err((500, e.to_string())),
    }
}

/// `POST /api/pairing/clear-pending` → `{"ok": true, "cleared": n}`.
pub fn clear_pending(home: &Path) -> Result<Value, HandlerError> {
    match open_store(home)?.clear_pending(None) {
        Ok(n) => Ok(json!({"ok": true, "cleared": n})),
        Err(e) => Err((500, e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // upstream tests/gateway/test_pairing.py
    #[test]
    fn code_lifecycle_and_storage_format() {
        let tmp = tempfile::tempdir().unwrap();
        let s = PairingStore::open(tmp.path()).unwrap();
        let code = s.generate_code("telegram", "42", "alice").unwrap().unwrap();
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|b| ALPHABET.contains(&b)));
        let pending = load(&tmp.path().join("platforms/pairing/telegram-pending.json"));
        let (id, entry) = pending.iter().next().unwrap();
        assert_eq!(id.len(), 16);
        assert!(entry["hash"].is_string() && entry["salt"].as_str().unwrap().len() == 32);
        assert!(
            !serde_json::to_string(entry).unwrap().contains(&code),
            "code never stored"
        );
        // Rate limited: one request per user per 10 min.
        assert_eq!(s.generate_code("telegram", "42", "alice").unwrap(), None);
        let spaced: String = code.chars().flat_map(|c| [c, ' ']).collect();
        let got = s
            .approve_code("telegram", &spaced.to_lowercase())
            .unwrap()
            .unwrap();
        assert_eq!(got["user_id"], "42");
        assert!(s.is_approved("telegram", "42"));
        assert_eq!(s.list_approved(Some("telegram"))[0]["user_name"], "alice");
        assert!(s.revoke("telegram", "42").unwrap());
        assert!(!s.is_approved("telegram", "42"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode =
                std::fs::metadata(tmp.path().join("platforms/pairing/telegram-approved.json"))
                    .unwrap()
                    .permissions()
                    .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn max_pending_and_lockout() {
        let tmp = tempfile::tempdir().unwrap();
        let s = PairingStore::open(tmp.path()).unwrap();
        for u in ["1", "2", "3"] {
            assert!(s.generate_code("discord", u, "").unwrap().is_some());
        }
        assert_eq!(s.generate_code("discord", "4", "").unwrap(), None);
        for _ in 0..MAX_FAILED_ATTEMPTS {
            assert!(s.approve_code("discord", "WRONGXXX").unwrap().is_none());
        }
        assert!(s.is_locked_out("discord"));
        // Request ids are admin-only and bypass the lockout.
        let rid = s.list_pending(Some("discord")).unwrap()[0]
            .request_id
            .clone();
        assert!(PairingStore::looks_like_request_id(&rid));
        assert!(s.approve_request("discord", &rid).unwrap().is_some());
        assert_eq!(s.clear_pending(None).unwrap(), 2);
    }

    #[test]
    fn approve_mirrors_configured_allowlist() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".env"), "DISCORD_ALLOWED_USERS=7\n").unwrap();
        let s = PairingStore::open(tmp.path()).unwrap();
        let code = s.generate_code("discord", "9", "bob").unwrap().unwrap();
        s.approve_code("discord", &code).unwrap().unwrap();
        let env = std::fs::read_to_string(tmp.path().join(".env")).unwrap();
        assert!(env.contains("DISCORD_ALLOWED_USERS=7,9"), "{env}");
        s.revoke("discord", "9").unwrap();
        let env = std::fs::read_to_string(tmp.path().join(".env")).unwrap();
        assert!(
            env.contains("DISCORD_ALLOWED_USERS=7") && !env.contains("7,9"),
            "{env}"
        );
    }

    #[test]
    fn legacy_dir_with_content_wins_and_declines_dedupe() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("pairing")).unwrap();
        std::fs::write(
            tmp.path().join("pairing/telegram-approved.json"),
            r#"{"5": {"user_name": "x", "approved_at": 1}}"#,
        )
        .unwrap();
        let s = PairingStore::open(tmp.path()).unwrap();
        assert!(s.is_approved("telegram", "5"));
        assert!(!s.has_recent_decline("telegram", "8"));
        s.record_decline("telegram", "8").unwrap();
        assert!(s.has_recent_decline("telegram", "8"));
    }
}
