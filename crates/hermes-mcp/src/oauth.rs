//! MCP OAuth 2.1: token storage in the upstream on-disk format, browser (PKCE + loopback
//! callback), CIMD, dynamic client registration, refresh with the cross-process fence, and
//! the device flow (ports of `tools/mcp/auth/{storage,flows,coordinator}.py` and the SDK's
//! `OAuthClientProvider`).

use std::collections::HashMap;
use std::io::IsTerminal;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, info, warn};

use crate::errors::McpError;
use crate::util::{
    atomic_write, form_encode, quote_all, random_bytes, read_json_lenient, sanitize_error,
    write_json_atomic,
};

pub const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub const CIMD_CLIENT_METADATA_URL: &str =
    "https://nousresearch.github.io/hermes-agent/docs/oauth/client-metadata.json";
pub const CIMD_PORTS: [u16; 5] = [27890, 27891, 27892, 27893, 27894];
const CONFIGURED_CLIENT_MARK: &str = "hermes_configured";
const METADATA_SERVER_KEY: &str = "hermes_server";
const REFRESH_FENCE_TIMEOUT: Duration = Duration::from_secs(60);
const BINDING_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const DISCOVERY_PROTOCOL_VERSION: &str = "2026-07-28";
const FIGMA_DCR_CLIENT_NAME: &str = "Claude Code";
const FIGMA_DEFAULT_SCOPE: &str = "mcp:connect";

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn auth_err(msg: impl Into<String>) -> McpError {
    McpError::Auth(msg.into())
}

// ---------------------------------------------------------------- models

/// `mcp.shared.auth.OAuthToken`.
#[derive(Debug, Clone, PartialEq)]
pub struct OAuthToken {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: Option<i64>,
    pub scope: Option<String>,
    pub refresh_token: Option<String>,
}

fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut start = true;
    for c in s.chars() {
        if c.is_alphabetic() {
            if start {
                out.extend(c.to_uppercase())
            } else {
                out.extend(c.to_lowercase())
            }
            start = false;
        } else {
            out.push(c);
            start = true;
        }
    }
    out
}

fn lax_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

impl OAuthToken {
    /// Validate like the pydantic model; `None` on a missing access token or a non-Bearer type.
    pub fn from_json(map: &Map<String, Value>) -> Option<Self> {
        let access_token = map.get("access_token")?.as_str()?.to_owned();
        let token_type = match map.get("token_type") {
            None => "Bearer".to_owned(),
            Some(Value::String(t)) => title_case(t),
            Some(_) => return None,
        };
        if token_type != "Bearer" {
            return None;
        }
        let opt_str = |k: &str| match map.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(()),
        };
        let expires_in = match map.get("expires_in") {
            None | Some(Value::Null) => None,
            Some(v) => Some(lax_int(v)?),
        };
        Some(Self {
            access_token,
            token_type,
            expires_in,
            scope: opt_str("scope").ok()?,
            refresh_token: opt_str("refresh_token").ok()?,
        })
    }

    /// `model_dump(mode="json", exclude_none=True)` in field order.
    pub fn to_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("access_token".into(), json!(self.access_token));
        m.insert("token_type".into(), json!(self.token_type));
        if let Some(e) = self.expires_in {
            m.insert("expires_in".into(), json!(e));
        }
        if let Some(s) = &self.scope {
            m.insert("scope".into(), json!(s));
        }
        if let Some(r) = &self.refresh_token {
            m.insert("refresh_token".into(), json!(r));
        }
        m
    }
}

const CLIENT_INFO_FIELDS: &[&str] = &[
    "response_types",
    "scope",
    "client_name",
    "client_uri",
    "logo_uri",
    "contacts",
    "tos_uri",
    "policy_uri",
    "jwks_uri",
    "jwks",
    "software_id",
    "software_version",
    "redirect_uris",
    "token_endpoint_auth_method",
    "grant_types",
    "application_type",
    "client_id",
    "client_secret",
    "client_id_issued_at",
    "client_secret_expires_at",
    "issuer",
];

/// `OAuthMetadata` fields typed `AnyHttpUrl`.
const URL_FIELDS: &[&str] = &[
    "issuer",
    "authorization_endpoint",
    "token_endpoint",
    "registration_endpoint",
    "service_documentation",
    "op_policy_uri",
    "op_tos_uri",
    "revocation_endpoint",
    "introspection_endpoint",
    "device_authorization_endpoint",
];

const METADATA_FIELDS: &[&str] = &[
    "issuer",
    "authorization_endpoint",
    "token_endpoint",
    "registration_endpoint",
    "scopes_supported",
    "response_types_supported",
    "response_modes_supported",
    "grant_types_supported",
    "token_endpoint_auth_methods_supported",
    "token_endpoint_auth_signing_alg_values_supported",
    "service_documentation",
    "ui_locales_supported",
    "op_policy_uri",
    "op_tos_uri",
    "revocation_endpoint",
    "revocation_endpoint_auth_methods_supported",
    "revocation_endpoint_auth_signing_alg_values_supported",
    "introspection_endpoint",
    "introspection_endpoint_auth_methods_supported",
    "introspection_endpoint_auth_signing_alg_values_supported",
    "code_challenge_methods_supported",
    "client_id_metadata_document_supported",
    "authorization_response_iss_parameter_supported",
    "authorization_grant_profiles_supported",
];

/// `OAuthClientInformationFull` validation + dump: placeholders read as omitted, defaults
/// applied, unknown keys dropped, field order kept.
pub fn normalize_client_info(data: &Map<String, Value>) -> Option<Map<String, Value>> {
    let clean: Map<String, Value> = data
        .iter()
        .filter(|(_, v)| !v.is_null() && v.as_str() != Some(""))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    clean.get("client_id")?.as_str()?;
    let mut out = Map::new();
    for field in CLIENT_INFO_FIELDS {
        let value = clean.get(*field).cloned().or_else(|| match *field {
            "response_types" => Some(json!(["code"])),
            "grant_types" => Some(json!(["authorization_code", "refresh_token"])),
            _ => None,
        });
        if let Some(v) = value {
            out.insert((*field).into(), v);
        }
    }
    Some(out)
}

/// `OAuthMetadata` (or the device variant) validation + dump.
pub fn normalize_metadata(data: &Map<String, Value>) -> Option<Map<String, Value>> {
    let device = data
        .get("device_authorization_endpoint")
        .is_some_and(|v| !v.is_null());
    let required: &[&str] = if device {
        &["issuer", "token_endpoint", "device_authorization_endpoint"]
    } else {
        &["issuer", "authorization_endpoint", "token_endpoint"]
    };
    if required
        .iter()
        .any(|k| !data.get(*k).is_some_and(Value::is_string))
    {
        return None;
    }
    // pydantic `AnyHttpUrl`: a `javascript:`/`file:` endpoint fails validation like upstream.
    let http_url = |v: &Value| {
        v.as_str()
            .and_then(|u| reqwest::Url::parse(u).ok())
            .is_some_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
    };
    if URL_FIELDS
        .iter()
        .any(|k| data.get(*k).is_some_and(|v| !v.is_null() && !http_url(v)))
    {
        return None;
    }
    let mut out = Map::new();
    for field in METADATA_FIELDS {
        let value = data
            .get(*field)
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| (*field == "response_types_supported").then(|| json!(["code"])));
        if let Some(v) = value {
            out.insert((*field).into(), v);
        }
    }
    if device {
        out.insert(
            "device_authorization_endpoint".into(),
            data["device_authorization_endpoint"].clone(),
        );
    }
    Some(out)
}

fn s<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str).filter(|v| !v.is_empty())
}

// ---------------------------------------------------------------- storage

/// `re.sub(r"[^\w\-]", "_", name).strip("_")[:128] or "default"`.
pub fn safe_filename(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed: String = replaced.trim_matches('_').chars().take(128).collect();
    if trimmed.is_empty() {
        "default".into()
    } else {
        trimmed
    }
}

/// `<home>/mcp-tokens/`.
pub fn token_dir(home: &Path) -> PathBuf {
    home.join("mcp-tokens")
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Absent → `None`; unparsable → `None` (logged); exists-but-unreadable → `Err` (`_read_json`).
fn read_json_strict(path: &Path) -> std::io::Result<Option<Value>> {
    match std::fs::read(path) {
        Ok(bytes) => match std::str::from_utf8(&bytes)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')).ok())
        {
            Some(v) => Ok(Some(v)),
            None => {
                warn!("Failed to read {}: invalid JSON", path.display());
                Ok(None)
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_private_json(path: &Path, data: &Map<String, Value>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        ensure_private_dir(dir)?;
    }
    write_json_atomic(path, &Value::Object(data.clone()), Some(0o600))
}

/// Exclusive advisory lock held until drop (`flock`, compatible with Python `fcntl.flock`).
pub struct FileLock(std::fs::File);

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

async fn lock_with_timeout(
    path: &Path,
    timeout: Duration,
    what: &str,
) -> Result<FileLock, McpError> {
    if let Some(dir) = path.parent() {
        ensure_private_dir(dir)
            .map_err(|e| auth_err(format!("{what} unavailable ({}): {e}", path.display())))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).map_err(|e| {
        auth_err(format!(
            "{what} unavailable ({}): {e}",
            path.file_name()
                .map(|f| f.to_string_lossy())
                .unwrap_or_default()
        ))
    })?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLock(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(auth_err(format!(
                        "{what} held by a peer for {:.0}s ({})",
                        timeout.as_secs_f64(),
                        path.file_name()
                            .map(|f| f.to_string_lossy())
                            .unwrap_or_default()
                    )));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(auth_err(format!(
                    "{what} unavailable on this filesystem: {e}"
                )));
            }
        }
    }
}

/// Take the refresh fence (`<tokens>.json.refresh.lock`) for one refresh generation; fails closed.
pub async fn acquire_refresh_fence(
    tokens_path: &Path,
    timeout: Duration,
) -> Result<FileLock, McpError> {
    let mut lock = tokens_path.as_os_str().to_owned();
    lock.push(".refresh.lock");
    lock_with_timeout(Path::new(&lock), timeout, "refresh fence").await
}

/// On-disk OAuth state for one server (`HermesTokenStorage`).
pub struct TokenStorage {
    home: PathBuf,
    name: String,
    pub loaded_issuer: Mutex<Option<String>>,
    pub loaded_client_configured: Mutex<bool>,
    pub loaded_metadata_server: Mutex<(bool, Option<String>)>,
    bound_issuer: Mutex<Option<String>>,
}

impl TokenStorage {
    pub fn new(home: &Path, server: &str) -> Self {
        Self {
            home: home.to_owned(),
            name: safe_filename(server),
            loaded_issuer: Mutex::new(None),
            loaded_client_configured: Mutex::new(false),
            loaded_metadata_server: Mutex::new((false, None)),
            bound_issuer: Mutex::new(None),
        }
    }

    fn path(&self, suffix: &str) -> PathBuf {
        token_dir(&self.home).join(format!("{}{suffix}", self.name))
    }

    pub fn tokens_path(&self) -> PathBuf {
        self.path(".json")
    }
    pub fn client_info_path(&self) -> PathBuf {
        self.path(".client.json")
    }
    pub fn meta_path(&self) -> PathBuf {
        self.path(".meta.json")
    }
    pub fn cimd_rejected_path(&self) -> PathBuf {
        self.path(".cimd-off")
    }
    pub fn client_binding_path(&self) -> PathBuf {
        self.path(".client-binding.json")
    }
    pub fn client_binding_lock_path(&self) -> PathBuf {
        self.path(".client-binding.lock")
    }

    fn read_object(path: &Path, label: &str) -> std::io::Result<Option<Map<String, Value>>> {
        match read_json_strict(path)? {
            None => Ok(None),
            Some(Value::Object(m)) => Ok(Some(m)),
            Some(other) => {
                warn!(
                    "Corrupt {label} at {} -- ignoring: expected a JSON object, got {}",
                    path.display(),
                    crate::errors::py_type_name(&other)
                );
                Ok(None)
            }
        }
    }

    /// Stored tokens with `expires_in` rebased from the absolute `expires_at` (`get_tokens`).
    pub fn get_tokens(&self) -> std::io::Result<Option<OAuthToken>> {
        *self.loaded_issuer.lock().expect("issuer") = None;
        let Some(mut data) = Self::read_object(&self.tokens_path(), "tokens")? else {
            return Ok(None);
        };
        *self.loaded_issuer.lock().expect("issuer") = data
            .remove("hermes_issuer")
            .and_then(|v| v.as_str().map(str::to_owned));
        match data.remove("expires_at") {
            Some(abs) if !abs.is_null() => {
                data.insert("expires_in".into(), json!(remaining_seconds(&abs)));
            }
            _ => {
                if let Some(rel) = data.get("expires_in").and_then(lax_int)
                    && let Ok(meta) = std::fs::metadata(self.tokens_path())
                    && let Ok(mtime) = meta.modified()
                {
                    let mtime = mtime
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    data.insert(
                        "expires_in".into(),
                        json!(remaining_seconds(&json!(mtime + rel as f64))),
                    );
                }
            }
        }
        let token = OAuthToken::from_json(&data);
        if token.is_none() {
            warn!(
                "Corrupt tokens at {} -- ignoring: validation failed",
                self.tokens_path().display()
            );
        }
        Ok(token)
    }

    /// Persist tokens with `expires_at` and the bound issuer (`set_tokens`).
    pub fn set_tokens(&self, tokens: &OAuthToken) -> std::io::Result<()> {
        let mut payload = tokens.to_json();
        if let Some(e) = tokens.expires_in {
            payload.insert("expires_at".into(), json!(now_secs() + e as f64));
        }
        if let Some(issuer) = self.bound_issuer.lock().expect("bound").clone() {
            payload.insert("hermes_issuer".into(), json!(issuer));
            *self.loaded_issuer.lock().expect("issuer") = Some(issuer);
        }
        write_private_json(&self.tokens_path(), &payload)?;
        debug!("OAuth tokens saved for {}", self.name);
        Ok(())
    }

    pub fn bind_issuer(&self, issuer: Option<&str>) {
        *self.bound_issuer.lock().expect("bound") =
            issuer.filter(|i| !i.is_empty()).map(str::to_owned);
    }

    /// Backfill `hermes_issuer` onto a pre-binding token file.
    pub fn stamp_issuer(&self, issuer: &str) {
        let Ok(Some(mut data)) = Self::read_object(&self.tokens_path(), "tokens") else {
            return;
        };
        if data
            .get("hermes_issuer")
            .is_some_and(|v| crate::util::truthy(Some(v)))
        {
            return;
        }
        data.insert("hermes_issuer".into(), json!(issuer));
        if write_private_json(&self.tokens_path(), &data).is_ok() {
            *self.loaded_issuer.lock().expect("issuer") = Some(issuer.to_owned());
        }
    }

    /// Drop the refresh token (and its issuer) from disk, keeping the access token.
    pub fn strip_refresh_token(&self) {
        let Ok(Some(mut data)) = Self::read_object(&self.tokens_path(), "tokens") else {
            return;
        };
        if !data
            .get("refresh_token")
            .is_some_and(|v| crate::util::truthy(Some(v)))
        {
            return;
        }
        data.remove("refresh_token");
        data.remove("hermes_issuer");
        *self.loaded_issuer.lock().expect("issuer") = None;
        if let Err(e) = write_private_json(&self.tokens_path(), &data) {
            warn!("Could not strip refresh token for {}: {e}", self.name);
            return;
        }
        info!(
            "Removed issuer-mismatched refresh token for {} (re-authorization will be required when the access token expires)",
            self.name
        );
    }

    fn coerce_secret_auth_method(data: &mut Map<String, Value>) -> bool {
        let method = data
            .get("token_endpoint_auth_method")
            .and_then(Value::as_str)
            .unwrap_or("");
        if s(data, "client_secret").is_some() && matches!(method, "" | "none") {
            data.insert(
                "token_endpoint_auth_method".into(),
                json!("client_secret_post"),
            );
            return true;
        }
        false
    }

    /// Stored client registration (`get_client_info`).
    pub fn get_client_info(&self) -> std::io::Result<Option<Map<String, Value>>> {
        let Some(mut data) = Self::read_object(&self.client_info_path(), "client info")? else {
            *self.loaded_client_configured.lock().expect("configured") = false;
            return Ok(None);
        };
        let configured = data.remove(CONFIGURED_CLIENT_MARK) == Some(Value::Bool(true));
        let coerced = Self::coerce_secret_auth_method(&mut data);
        let Some(info) = normalize_client_info(&data) else {
            warn!(
                "Corrupt client info at {} -- ignoring: validation failed for client_id",
                self.client_info_path().display()
            );
            *self.loaded_client_configured.lock().expect("configured") = false;
            return Ok(None);
        };
        *self.loaded_client_configured.lock().expect("configured") = configured;
        if coerced {
            if configured {
                self.write_configured_client_info(&info)?
            } else {
                write_private_json(&self.client_info_path(), &info)?
            }
        }
        Ok(Some(info))
    }

    pub fn write_configured_client_info(&self, info: &Map<String, Value>) -> std::io::Result<()> {
        let mut data = normalize_client_info(info).unwrap_or_else(|| info.clone());
        data.insert(CONFIGURED_CLIENT_MARK.into(), Value::Bool(true));
        write_private_json(&self.client_info_path(), &data)
    }

    pub fn set_client_info(&self, info: &Map<String, Value>) -> std::io::Result<()> {
        let mut data = normalize_client_info(info).unwrap_or_else(|| info.clone());
        Self::coerce_secret_auth_method(&mut data);
        write_private_json(&self.client_info_path(), &data)
    }

    /// Persist discovered metadata with the server it was fetched for (`save_oauth_metadata`).
    pub fn save_oauth_metadata(
        &self,
        metadata: &Map<String, Value>,
        server: Option<&str>,
        known: bool,
    ) -> std::io::Result<()> {
        let mut data = normalize_metadata(metadata).unwrap_or_else(|| metadata.clone());
        if known {
            data.insert(
                METADATA_SERVER_KEY.into(),
                server
                    .filter(|s| !s.is_empty())
                    .map_or(Value::Null, |s| json!(s)),
            );
        }
        write_private_json(&self.meta_path(), &data)
    }

    /// Cached discovery; unreadable reads as absent (`load_oauth_metadata`).
    pub fn load_oauth_metadata(&self) -> Option<Map<String, Value>> {
        let mut data = match Self::read_object(&self.meta_path(), "OAuth metadata") {
            Ok(Some(d)) => d,
            Ok(None) => return None,
            Err(e) => {
                warn!(
                    "Unreadable OAuth metadata cache for {} (re-discovering): {e}",
                    self.name
                );
                return None;
            }
        };
        let known = data.contains_key(METADATA_SERVER_KEY);
        let server = data
            .remove(METADATA_SERVER_KEY)
            .and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned));
        let meta = normalize_metadata(&data)?;
        *self.loaded_metadata_server.lock().expect("label") = (known, server);
        Some(meta)
    }

    pub fn mark_cimd_rejected(&self) {
        let _ = ensure_private_dir(&token_dir(&self.home))
            .and_then(|_| std::fs::write(self.cimd_rejected_path(), b""));
    }

    pub fn cimd_rejected(&self) -> bool {
        self.cimd_rejected_path().exists()
    }

    fn configured_client_field(&self, client_id: &str, key: &str) -> Option<String> {
        let data = read_json_lenient(&self.client_binding_path())?;
        if data.get("client_id").and_then(Value::as_str) != Some(client_id) {
            return None;
        }
        data.get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    }

    /// The authorization server a configured `oauth.client_id` first signed in with.
    pub fn configured_client_issuer(&self, client_id: &str) -> Option<String> {
        self.configured_client_field(client_id, "issuer")
    }

    /// Record `issuer` for the configured client unless one is recorded (under the binding lock).
    pub async fn bind_configured_client(
        &self,
        client_id: &str,
        issuer: &str,
    ) -> Result<(), McpError> {
        let _lock = lock_with_timeout(
            &self.client_binding_lock_path(),
            BINDING_LOCK_TIMEOUT,
            "MCP OAuth client binding lock",
        )
        .await?;
        if self.configured_client_issuer(client_id).is_none() {
            let data = Map::from_iter([
                ("client_id".to_owned(), json!(client_id)),
                ("issuer".to_owned(), json!(issuer)),
            ]);
            write_private_json(&self.client_binding_path(), &data)
                .map_err(|e| auth_err(e.to_string()))?;
        }
        Ok(())
    }

    /// Delete stored state; the `.refresh.lock` and binding survive (`remove`).
    pub fn remove(&self, keep_metadata: bool) {
        let mut paths = vec![
            self.tokens_path(),
            self.client_info_path(),
            self.cimd_rejected_path(),
        ];
        if !keep_metadata {
            paths.push(self.meta_path());
        }
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    /// filename → bytes of the token/client/meta files, for `restore`.
    pub fn snapshot(&self) -> HashMap<String, Vec<u8>> {
        [
            self.tokens_path(),
            self.client_info_path(),
            self.meta_path(),
        ]
        .into_iter()
        .filter_map(|p| {
            Some((
                p.file_name()?.to_string_lossy().into_owned(),
                std::fs::read(&p).ok()?,
            ))
        })
        .collect()
    }

    pub fn restore(&self, snapshot: &HashMap<String, Vec<u8>>) {
        self.remove(false);
        let dir = token_dir(&self.home);
        for (name, data) in snapshot {
            if let Err(e) = atomic_write(&dir.join(name), data, Some(0o600)) {
                warn!("Failed to restore OAuth state {name}: {e}");
            }
        }
    }

    /// Discard a dead DCR client (`invalid_client`) plus stale metadata, keeping one `.bak`.
    pub fn poison_client_registration(&self) -> bool {
        let path = self.client_info_path();
        let Ok(bytes) = std::fs::read(&path) else {
            return false;
        };
        let backup = path.with_file_name(format!(
            "{}.bak",
            path.file_name()
                .map(|f| f.to_string_lossy())
                .unwrap_or_default()
        ));
        if let Err(e) = atomic_write(&backup, &bytes, Some(0o600)) {
            warn!("Could not back up client info at {}: {e}", path.display());
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(self.meta_path());
        warn!(
            "MCP OAuth '{}': cached client registration rejected as invalid_client; removed client.json + meta.json \
             (backup at {}) to force re-registration",
            self.name,
            backup
                .file_name()
                .map(|f| f.to_string_lossy())
                .unwrap_or_default()
        );
        true
    }

    pub fn has_cached_tokens(&self) -> std::io::Result<bool> {
        match std::fs::metadata(self.tokens_path()) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// `stat()` stamp of the token and client files: what any re-authorization rewrites.
    pub fn credential_stamp(&self) -> Vec<Option<(SystemTime, u64)>> {
        [self.tokens_path(), self.client_info_path()]
            .iter()
            .map(|p| {
                std::fs::metadata(p)
                    .ok()
                    .and_then(|m| Some((m.modified().ok()?, m.len())))
            })
            .collect()
    }
}

fn remaining_seconds(abs: &Value) -> i64 {
    match abs {
        Value::Number(n) => n
            .as_f64()
            .map(|f| f - now_secs())
            .filter(|r| r.is_finite() && *r > 0.0)
            .map_or(0, |r| r as i64),
        _ => 0,
    }
}

/// Delete stored OAuth tokens and client info for a server (`remove_oauth_tokens`).
pub fn remove_oauth_tokens(home: &Path, server: &str) {
    TokenStorage::new(home, server).remove(false);
    info!("OAuth tokens removed for '{server}'");
}

// ---------------------------------------------------------------- URLs and issuers

fn origin_of(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => {
            let mut o = format!("{}://{}", u.scheme(), u.host_str().unwrap_or(""));
            if let Some(p) = u.port() {
                o.push_str(&format!(":{p}"));
            }
            o
        }
        Err(_) => String::new(),
    }
}

/// RFC 8707 canonical resource (`resource_url_from_server_url`).
pub fn resource_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut u) => {
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => url.to_owned(),
    }
}

/// `check_resource_allowed`: same origin and a path under the configured one.
pub fn resource_allowed(requested: &str, configured: &str) -> bool {
    let (Ok(r), Ok(c)) = (
        reqwest::Url::parse(requested),
        reqwest::Url::parse(configured),
    ) else {
        return false;
    };
    if r.scheme() != c.scheme()
        || r.host_str() != c.host_str()
        || r.port_or_known_default() != c.port_or_known_default()
    {
        return false;
    }
    let with_slash = |p: &str| {
        if p.ends_with('/') {
            p.to_owned()
        } else {
            format!("{p}/")
        }
    };
    with_slash(r.path()).starts_with(&with_slash(c.path()))
}

/// RFC 8414 string comparison, tolerating a root issuer's trailing slash (`issuers_match`).
pub fn issuers_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    longer == format!("{shorter}/") && shorter == origin_of(shorter)
}

fn prm_discovery_urls(www_auth_url: Option<&str>, server_url: &str) -> Vec<String> {
    let mut urls: Vec<String> = www_auth_url.map(str::to_owned).into_iter().collect();
    let base = origin_of(server_url);
    if let Ok(u) = reqwest::Url::parse(server_url)
        && !u.path().is_empty()
        && u.path() != "/"
    {
        urls.push(format!(
            "{base}/.well-known/oauth-protected-resource{}",
            u.path()
        ));
    }
    urls.push(format!("{base}/.well-known/oauth-protected-resource"));
    urls
}

fn asm_discovery_urls(auth_server_url: Option<&str>, server_url: &str) -> Vec<String> {
    let Some(asu) = auth_server_url else {
        return vec![format!(
            "{}/.well-known/oauth-authorization-server",
            origin_of(server_url)
        )];
    };
    let base = origin_of(asu);
    let path = reqwest::Url::parse(asu)
        .map(|u| u.path().to_owned())
        .unwrap_or_default();
    if !path.is_empty() && path != "/" {
        let p = path.trim_end_matches('/');
        return vec![
            format!("{base}/.well-known/oauth-authorization-server{p}"),
            format!("{base}/.well-known/openid-configuration{p}"),
            format!("{base}{p}/.well-known/openid-configuration"),
        ];
    }
    vec![
        format!("{base}/.well-known/oauth-authorization-server"),
        format!("{base}/.well-known/openid-configuration"),
    ]
}

/// A field of a `WWW-Authenticate` header (`extract_field_from_www_auth`).
pub fn www_auth_field(header: Option<&str>, field: &str) -> Option<String> {
    let header = header?;
    let re = regex::Regex::new(&format!(
        r#"{}=(?:"([^"]+)"|([^\s,]+))"#,
        regex::escape(field)
    ))
    .ok()?;
    let caps = re.captures(header)?;
    caps.get(1)
        .or_else(|| caps.get(2))
        .map(|m| m.as_str().to_owned())
}

/// Figma's hosted remote MCP (`_is_figma_remote_mcp`).
fn is_figma_remote(server: &str, url: &str) -> bool {
    let lower = url.to_lowercase();
    let host = reqwest::Url::parse(&lower)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    if host == "mcp.figma.com"
        || ((host == "figma.com" || host.ends_with(".figma.com")) && lower.contains("/mcp"))
    {
        return true;
    }
    server.to_lowercase().contains("figma") && (url.is_empty() || host.contains("figma"))
}

/// Provider-specific OAuth defaults for unset keys (`apply_oauth_provider_defaults`).
pub fn apply_provider_defaults(cfg: &mut Map<String, Value>, server: &str, url: &str) {
    if is_figma_remote(server, url) {
        if s(cfg, "client_name").is_none() {
            cfg.insert("client_name".into(), json!(FIGMA_DCR_CLIENT_NAME));
            info!(
                "MCP OAuth '{server}': Figma DCR allowlist — registering as client_name={FIGMA_DCR_CLIENT_NAME:?} (override via oauth.client_name)"
            );
        }
        if s(cfg, "scope").is_none() {
            cfg.insert("scope".into(), json!(FIGMA_DEFAULT_SCOPE));
        }
        if s(cfg, "token_endpoint_auth_method").is_none() {
            cfg.insert(
                "token_endpoint_auth_method".into(),
                json!("client_secret_post"),
            );
        }
    }
}

/// A DCR 403/404 turned into a next step (`humanize_oauth_registration_error`).
pub fn humanize_registration_error(server: &str, msg: &str, url: &str) -> Option<String> {
    let lowered = msg.to_lowercase();
    let mentions_reg = ["regist", "dcr", "dynamic client"]
        .iter()
        .any(|k| lowered.contains(k));
    if msg.contains("404")
        && (lowered.contains("not found") || lowered.contains("/register"))
        && mentions_reg
    {
        return Some(format!(
            "'{server}' does not support automatic client registration — the registration request returned 404 (typical \
             for Google's hosted Gmail/Drive MCP servers and other providers without RFC 7591 dynamic client registration). \
             Create an OAuth client for this provider and add it under config.yaml as `oauth: {{client_id: ..., \
             client_secret: ...}}`, then re-run:\n  hermes mcp login {server}"
        ));
    }
    let looks = (msg.contains("403") || lowered.contains("forbidden"))
        && (mentions_reg
            || matches!(
                lowered.trim(),
                "forbidden" | "403 forbidden" | "http 403: forbidden"
            )
            || (msg.contains("403") && lowered.contains("forbidden")));
    if !looks {
        return None;
    }
    if is_figma_remote(server, url) {
        return Some(format!(
            "'{server}' is Figma's remote MCP — DCR is allowlisted by exact client_name (\"{FIGMA_DCR_CLIENT_NAME}\" and \
             \"Codex\" work; most other names 403). Hermes defaults to client_name: '{FIGMA_DCR_CLIENT_NAME}' automatically. \
             If you set oauth.client_name yourself, change it to one of those, or clear it and re-run:\n  hermes mcp login {server}"
        ));
    }
    Some(format!(
        "'{server}' only allows pre-approved OAuth clients — it rejected client registration (403), so no browser flow can \
         start. Options: set oauth.client_name to a name the provider allowlists, add a pre-registered client (oauth: \
         {{client_id: ..., client_secret: ...}}), or use the provider's stdio / API-key / local server instead."
    ))
}

fn valid_cimd_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    u.scheme() == "https"
        && !matches!(u.path(), "" | "/")
        && u.username().is_empty()
        && u.password().is_none()
        && u.fragment().is_none()
        && !u.path().split('/').any(|seg| seg == "." || seg == "..")
}

// ---------------------------------------------------------------- callback listener

static RESERVED: LazyLock<Mutex<HashMap<u16, StdTcpListener>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static ASSIGNED_CIMD: LazyLock<Mutex<Vec<u16>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Bind `127.0.0.1:port` (0 = ephemeral) and park it until the waiter adopts it.
fn bind_reserved(port: u16) -> Option<u16> {
    let listener = StdTcpListener::bind(("127.0.0.1", port)).ok()?;
    let bound = listener.local_addr().ok()?.port();
    let mut reserved = RESERVED.lock().expect("reserved");
    while reserved.len() >= 8 {
        let Some(stale) = reserved.keys().copied().find(|p| !CIMD_PORTS.contains(p)) else {
            break;
        };
        reserved.remove(&stale);
    }
    reserved.insert(bound, listener);
    Some(bound)
}

fn pick_cimd_port() -> Option<u16> {
    let mut assigned = ASSIGNED_CIMD.lock().expect("cimd");
    for port in CIMD_PORTS {
        if !assigned.contains(&port) && bind_reserved(port).is_some() {
            assigned.push(port);
            return Some(port);
        }
    }
    assigned.first().copied()
}

/// `code/state/error/iss` of a redirect query (`_parse_redirect_query`).
pub fn parse_redirect_query(query: &str) -> HashMap<String, String> {
    let url = reqwest::Url::parse(&format!("http://x/?{}", query.trim_start_matches('?'))).ok();
    let mut out = HashMap::new();
    for (k, v) in url.iter().flat_map(|u| u.query_pairs()) {
        if matches!(k.as_ref(), "code" | "state" | "error" | "iss") {
            out.entry(k.into_owned()).or_insert_with(|| v.into_owned());
        }
    }
    out
}

fn callback_page(heading: &str, subtitle: &str) -> String {
    let esc = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"referrer\" content=\"no-referrer\">\n\
         <title>{} — Hermes Agent</title>\n</head>\n<body>\n<main role=\"status\">\n<h1>{}</h1>\n<p>{}</p>\n</main>\n</body>\n</html>\n",
        esc(heading.trim_end_matches('.')),
        esc(heading),
        esc(subtitle)
    )
}

/// Result of the authorization redirect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationCode {
    pub code: String,
    pub state: Option<String>,
    pub iss: Option<String>,
}

/// Serve `/callback` on `port` until a code or error arrives or `timeout` elapses.
pub async fn wait_for_callback(
    port: u16,
    timeout: Duration,
    cimd_url: Option<&str>,
) -> Result<AuthorizationCode, McpError> {
    let parked = RESERVED.lock().expect("reserved").remove(&port);
    let std_listener = match parked {
        Some(l) => l,
        None => StdTcpListener::bind(("127.0.0.1", port)).map_err(|e| {
            auth_err(format!(
                "OAuth callback port {port} is already in use ({e}). Close any other in-progress login, or set a free \
                 `oauth.redirect_port` in the server config, then retry."
            ))
        })?,
    };
    std_listener
        .set_nonblocking(true)
        .map_err(|e| auth_err(e.to_string()))?;
    let listener =
        tokio::net::TcpListener::from_std(std_listener).map_err(|e| auth_err(e.to_string()))?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let accepted = tokio::time::timeout_at(deadline, listener.accept()).await;
        let Ok(Ok((mut stream, _))) = accepted else {
            if accepted.is_err() {
                let hint = cimd_url.map_or(String::new(), |u| {
                    format!(
                        " If the browser showed an invalid-client error instead of an approval prompt, the authorization server \
                         rejected Hermes' Client ID Metadata Document ({u}); set ``cimd: false`` under that server's ``oauth:`` \
                         block in config.yaml to authorize via dynamic client registration instead."
                    )
                });
                return Err(auth_err(format!(
                    "OAuth callback timed out — no authorization code received. Ensure you completed the browser authorization flow.{hint}"
                )));
            }
            continue;
        };
        let mut buf = vec![0u8; 8192];
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(0);
        let request = String::from_utf8_lossy(&buf[..n]);
        let target = request
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
        let parsed = parse_redirect_query(query);
        let (status, body) = match (parsed.get("code"), parsed.get("error")) {
            (None, None) => (
                404,
                callback_page("Not found.", "Return to Hermes Agent to continue."),
            ),
            (Some(_), _) => (
                200,
                callback_page(
                    "Authorization received.",
                    "You can close this tab and return to Hermes Agent.",
                ),
            ),
            (None, Some(err)) => {
                if err == "access_denied" {
                    (
                        200,
                        callback_page(
                            "Sign-in canceled.",
                            "You can close this tab and try again from Hermes Agent.",
                        ),
                    )
                } else {
                    (
                        200,
                        callback_page(
                            "Authorization failed.",
                            &format!("Error: {err}. Return to Hermes Agent to try again."),
                        ),
                    )
                }
            }
        };
        let reason = if status == 200 { "OK" } else { "Not Found" };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
        if let Some(err) = parsed.get("error") {
            return Err(auth_err(format!("OAuth authorization failed: {err}")));
        }
        if let Some(code) = parsed.get("code") {
            return Ok(AuthorizationCode {
                code: code.clone(),
                state: parsed.get("state").cloned(),
                iss: parsed.get("iss").cloned(),
            });
        }
    }
}

// ---------------------------------------------------------------- provider

/// Receives the authorization URL.
pub type AuthUrlSink = Arc<dyn Fn(String) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;
/// Delivers the authorization redirect.
pub type CallbackSource =
    Arc<dyn Fn() -> BoxFuture<'static, Result<AuthorizationCode, String>> + Send + Sync>;

/// Where the user completes the browser step.
#[derive(Clone, Default)]
pub struct OAuthUi {
    /// Receives the authorization URL (dashboard/Desktop); `None` prints it and opens a browser.
    pub on_authorization_url: Option<AuthUrlSink>,
    /// Delivers the redirect (dashboard callback route); `None` serves the loopback listener.
    pub callback: Option<CallbackSource>,
    /// Redirect URI of the `callback` surface.
    pub redirect_uri: Option<String>,
    /// `Some(true)` forces interactive (GUI flows), `Some(false)` suppresses (background
    /// discovery); `None` asks whether stdin is a terminal.
    pub interactive: Option<bool>,
}

impl OAuthUi {
    fn is_interactive(&self) -> bool {
        self.interactive
            .unwrap_or_else(|| std::io::stdin().is_terminal())
    }
}

fn non_interactive(lead: &str) -> McpError {
    auth_err(format!(
        "{lead} Run `hermes mcp login <server>` interactively to (re)authorize, then restart or reload the gateway."
    ))
}

#[derive(Default)]
struct ProviderState {
    initialized: bool,
    tokens: Option<OAuthToken>,
    expiry: Option<f64>,
    client_info: Option<Map<String, Value>>,
    client_configured: bool,
    metadata: Option<Map<String, Value>>,
    metadata_label: (bool, Option<String>),
    prm: Option<Map<String, Value>>,
    auth_server_url: Option<String>,
    scope: Option<String>,
    stamp: Vec<Option<(SystemTime, u64)>>,
}

impl ProviderState {
    fn token_valid(&self) -> bool {
        self.tokens
            .as_ref()
            .is_some_and(|t| !t.access_token.is_empty())
            && self.expiry.is_none_or(|e| now_secs() <= e)
    }

    fn can_refresh(&self) -> bool {
        self.tokens
            .as_ref()
            .is_some_and(|t| t.refresh_token.is_some())
            && self.client_info.is_some()
    }

    fn set_tokens(&mut self, t: OAuthToken) {
        self.expiry = t.expires_in.map(|e| {
            if e <= 0 {
                now_secs() - 1.0
            } else {
                now_secs() + e as f64
            }
        });
        self.tokens = Some(t);
    }

    fn issuer(&self) -> Option<String> {
        self.metadata
            .as_ref()
            .and_then(|m| s(m, "issuer"))
            .map(|i| i.trim_end_matches('/').to_owned())
            .filter(|i| !i.is_empty())
    }
}

/// OAuth client for one MCP server (`HermesMCPOAuthProvider` + `MCPOAuthManager` entry).
pub struct OAuthProvider {
    server: String,
    server_url: String,
    cfg: Map<String, Value>,
    pub storage: TokenStorage,
    http: reqwest::Client,
    ui: OAuthUi,
    state: tokio::sync::Mutex<ProviderState>,
}

impl OAuthProvider {
    /// `prepare_oauth_config` + provider build; `oauth` is the server's `oauth:` block.
    pub fn new(
        home: &Path,
        server: &str,
        server_url: &str,
        oauth: Option<&Map<String, Value>>,
        ui: OAuthUi,
    ) -> Result<Self, McpError> {
        let mut cfg = oauth.cloned().unwrap_or_default();
        apply_provider_defaults(&mut cfg, server, server_url);
        let ua = format!("Hermes-Agent/{}", env!("CARGO_PKG_VERSION"));
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(ua);
        if reqwest::Url::parse(server_url)
            .ok()
            .and_then(|u| u.host_str().map(crate::transport::is_loopback_host))
            .unwrap_or(false)
        {
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(|e| auth_err(e.to_string()))?;
        Ok(Self {
            server: server.into(),
            server_url: server_url.into(),
            cfg,
            storage: TokenStorage::new(home, server),
            http,
            ui,
            state: Default::default(),
        })
    }

    fn configured_client(&self) -> Option<(String, Option<String>)> {
        s(&self.cfg, "client_id").map(|id| {
            (
                id.to_owned(),
                s(&self.cfg, "client_secret").map(str::to_owned),
            )
        })
    }

    async fn init(&self, st: &mut ProviderState) -> Result<(), McpError> {
        if st.initialized {
            return Ok(());
        }
        st.tokens = self.storage.get_tokens().map_err(|e| {
            auth_err(format!(
                "unreadable OAuth tokens for '{}': {e}",
                self.server
            ))
        })?;
        st.client_info = self.storage.get_client_info().map_err(|e| {
            auth_err(format!(
                "unreadable OAuth client info for '{}': {e}",
                self.server
            ))
        })?;
        st.client_configured = *self
            .storage
            .loaded_client_configured
            .lock()
            .expect("configured");
        if st.metadata.is_none()
            && let Some(meta) = self.storage.load_oauth_metadata()
        {
            st.metadata = Some(meta);
            st.metadata_label = self
                .storage
                .loaded_metadata_server
                .lock()
                .expect("label")
                .clone();
        }
        self.enforce_refresh_issuer(st);
        let expires_in = st.tokens.as_ref().and_then(|t| t.expires_in);
        st.expiry = expires_in.map(|e| {
            if e <= 0 {
                now_secs() - 1.0
            } else {
                now_secs() + e as f64
            }
        });
        st.stamp = self.storage.credential_stamp();
        st.initialized = true;
        Ok(())
    }

    /// Never send a refresh token to an issuer other than the one that minted it.
    fn enforce_refresh_issuer(&self, st: &mut ProviderState) {
        let Some(current) = st.issuer() else { return };
        let Some(tokens) = st.tokens.as_mut().filter(|t| t.refresh_token.is_some()) else {
            return;
        };
        let stored = self
            .storage
            .loaded_issuer
            .lock()
            .expect("issuer")
            .clone()
            .map(|i| i.trim_end_matches('/').to_owned())
            .filter(|i| !i.is_empty());
        match stored {
            None => self.storage.stamp_issuer(&current),
            Some(stored) if stored != current => {
                warn!(
                    "MCP OAuth: authorization server issuer changed ({stored} -> {current}); dropping the stored refresh token rather than sending it to a different issuer"
                );
                self.storage.strip_refresh_token();
                tokens.refresh_token = None;
            }
            Some(_) => {}
        }
    }

    /// The access token to send, refreshing an expired one first.
    pub async fn bearer(&self) -> Result<Option<String>, McpError> {
        let mut st = self.state.lock().await;
        self.init(&mut st).await?;
        if !st.token_valid() && st.can_refresh() && !self.refresh(&mut st).await? {
            st.initialized = false;
        }
        Ok(st
            .token_valid()
            .then(|| st.tokens.as_ref().map(|t| t.access_token.clone()))
            .flatten())
    }

    /// Re-read state when another process rewrote it; then refresh if possible. True when a
    /// usable token is available (`MCPOAuthManager.handle_401`).
    pub async fn recover(&self) -> Result<bool, McpError> {
        let mut st = self.state.lock().await;
        if self.storage.credential_stamp() != st.stamp {
            st.initialized = false;
        }
        self.init(&mut st).await?;
        if st.can_refresh() && !self.refresh(&mut st).await? {
            return Ok(false);
        }
        Ok(st.token_valid())
    }

    fn token_endpoint(&self, st: &ProviderState) -> String {
        st.metadata
            .as_ref()
            .and_then(|m| s(m, "token_endpoint"))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}/token", origin_of(&self.server_url)))
    }

    fn resource(&self, st: &ProviderState) -> String {
        let res = resource_url(&self.server_url);
        match st.prm.as_ref().and_then(|p| s(p, "resource")) {
            Some(prm) if resource_allowed(&res, prm) => prm.to_owned(),
            _ => res,
        }
    }

    /// Client authentication for a token request (`OAuthContext.prepare_token_auth`).
    fn token_auth(
        &self,
        st: &ProviderState,
        form: &mut Vec<(String, String)>,
    ) -> Result<Option<String>, McpError> {
        let Some(info) = &st.client_info else {
            return Ok(None);
        };
        let method = info
            .get("token_endpoint_auth_method")
            .and_then(Value::as_str);
        let secret = s(info, "client_secret");
        let id = s(info, "client_id").unwrap_or("");
        match (method, secret) {
            (Some("client_secret_basic"), Some(secret)) => {
                form.retain(|(k, _)| k != "client_secret");
                let creds = format!("{}:{}", quote_all(id), quote_all(secret));
                Ok(Some(format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(creds)
                )))
            }
            (Some("client_secret_post"), Some(secret)) => {
                form.retain(|(k, _)| k != "client_id" && k != "client_secret");
                form.push(("client_id".into(), id.into()));
                form.push(("client_secret".into(), secret.into()));
                Ok(None)
            }
            (
                None
                | Some("none" | "client_secret_post" | "client_secret_basic" | "private_key_jwt"),
                _,
            ) => Ok(None),
            (Some(other), _) => Err(auth_err(format!(
                "Registered client uses unsupported token_endpoint_auth_method '{other}'"
            ))),
        }
    }

    async fn post_token(
        &self,
        st: &ProviderState,
        mut form: Vec<(String, String)>,
    ) -> Result<reqwest::Response, McpError> {
        let basic = self.token_auth(st, &mut form)?;
        let pairs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let mut rb = self
            .http
            .post(self.token_endpoint(st))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form_encode(&pairs));
        if let Some(b) = basic {
            rb = rb.header("Authorization", b);
        }
        if let Some(ua) = s(&self.cfg, "user_agent")
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            rb = rb.header("User-Agent", ua);
        }
        rb.send()
            .await
            .map_err(|e| auth_err(format!("OAuth token request failed: {e}")))
    }

    fn store_tokens(&self, st: &mut ProviderState, tokens: OAuthToken) -> Result<(), McpError> {
        self.storage.bind_issuer(st.issuer().as_deref());
        self.storage
            .set_tokens(&tokens)
            .map_err(|e| auth_err(e.to_string()))?;
        st.set_tokens(tokens);
        st.stamp = self.storage.credential_stamp();
        Ok(())
    }

    /// A peer-rotated pair on disk differing from ours (`_hermes_rotated_candidate`).
    fn rotated_candidate(&self, st: &ProviderState) -> Option<OAuthToken> {
        let stored = self.storage.get_tokens().ok().flatten()?;
        let stored_refresh = stored.refresh_token.clone().filter(|r| !r.is_empty())?;
        if stored.access_token.is_empty()
            || Some(&stored_refresh) == st.tokens.as_ref().and_then(|t| t.refresh_token.as_ref())
        {
            return None;
        }
        Some(stored)
    }

    /// Refresh under the cross-process fence; false when the grant is gone.
    async fn refresh(&self, st: &mut ProviderState) -> Result<bool, McpError> {
        let _fence =
            acquire_refresh_fence(&self.storage.tokens_path(), REFRESH_FENCE_TIMEOUT).await?;
        if let Some(candidate) = self.rotated_candidate(st) {
            st.set_tokens(candidate);
            self.enforce_refresh_issuer(st);
            if st
                .tokens
                .as_ref()
                .is_some_and(|t| t.refresh_token.is_none())
                || st.token_valid()
            {
                return Ok(st.token_valid());
            }
        }
        let Some(refresh_token) = st.tokens.as_ref().and_then(|t| t.refresh_token.clone()) else {
            return Ok(false);
        };
        let client_id = st
            .client_info
            .as_ref()
            .and_then(|i| s(i, "client_id"))
            .unwrap_or("")
            .to_owned();
        let form = vec![
            ("grant_type".into(), "refresh_token".into()),
            ("refresh_token".into(), refresh_token),
            ("client_id".into(), client_id),
            ("resource".into(), self.resource(st)),
        ];
        let resp = self.post_token(st, form).await?;
        if !resp.status().is_success() {
            warn!("Token refresh failed: {}", resp.status().as_u16());
            if let Some(candidate) = self.rotated_candidate(st) {
                let previous = st.tokens.clone();
                st.set_tokens(candidate);
                self.enforce_refresh_issuer(st);
                if st.tokens.as_ref().is_some_and(|t| {
                    t.refresh_token.is_some() && t.expires_in.is_none_or(|e| e > 0)
                }) && st.token_valid()
                {
                    info!("Recovered a peer-rotated refresh token instead of clearing the session");
                    return Ok(true);
                }
                if let Some(p) = previous {
                    st.set_tokens(p);
                }
            }
            st.tokens = None;
            st.expiry = None;
            return Ok(false);
        }
        let body: Map<String, Value> = resp.json().await.unwrap_or_default();
        let Some(mut tokens) = OAuthToken::from_json(&body) else {
            warn!("Invalid refresh response");
            st.tokens = None;
            return Ok(false);
        };
        if let Some(prior) = &st.tokens {
            tokens.refresh_token = tokens.refresh_token.or_else(|| prior.refresh_token.clone());
            tokens.scope = tokens.scope.or_else(|| prior.scope.clone());
        }
        self.store_tokens(st, tokens)?;
        Ok(true)
    }

    async fn get(&self, url: &str) -> Result<reqwest::Response, McpError> {
        self.http
            .get(url)
            .header("MCP-Protocol-Version", DISCOVERY_PROTOCOL_VERSION)
            .send()
            .await
            .map_err(|e| auth_err(format!("OAuth discovery request to {url} failed: {e}")))
    }

    /// RFC 9728 + RFC 8414 discovery (`_auth_flow` steps 1–2).
    async fn discover(
        &self,
        st: &mut ProviderState,
        www_auth: Option<&str>,
    ) -> Result<(), McpError> {
        let mut prm_failed = None;
        for url in prm_discovery_urls(
            www_auth_field(www_auth, "resource_metadata").as_deref(),
            &self.server_url,
        ) {
            let resp = self.get(&url).await?;
            let status = resp.status().as_u16();
            if status >= 500 || status == 429 {
                prm_failed = Some(status);
            }
            if status != 200 {
                continue;
            }
            let Ok(prm) = resp.json::<Map<String, Value>>().await else {
                continue;
            };
            let servers: Vec<String> = prm
                .get("authorization_servers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if s(&prm, "resource").is_none() || servers.is_empty() {
                continue;
            }
            let expected = resource_url(&self.server_url);
            let declared = s(&prm, "resource").unwrap_or_default().to_owned();
            if !resource_allowed(&expected, &declared) {
                return Err(auth_err(format!(
                    "Protected resource {declared} does not match expected {expected}"
                )));
            }
            st.auth_server_url = Some(servers[0].clone());
            st.prm = Some(prm);
            prm_failed = None;
            break;
        }
        if st.prm.is_none()
            && let Some(code) = prm_failed
        {
            return Err(auth_err(format!(
                "Protected resource metadata request failed: HTTP {code}"
            )));
        }
        let mut expected = st
            .auth_server_url
            .clone()
            .unwrap_or_else(|| origin_of(&self.server_url));
        if let Some(info) = &st.client_info {
            let cimd = s(&self.cfg, "_cimd_url").is_some_and(|u| s(info, "client_id") == Some(u));
            if !cimd
                && let Some(bound) = s(info, "issuer")
                && !issuers_match(bound, &expected)
            {
                debug!(
                    "Authorization server changed; discarding bound credentials and re-registering"
                );
                st.client_info = None;
                st.tokens = None;
                st.metadata = None;
            }
        }
        for url in asm_discovery_urls(st.auth_server_url.as_deref(), &self.server_url) {
            let resp = self.get(&url).await?;
            let status = resp.status().as_u16();
            if status == 200 {
                let Ok(data) = resp.json::<Map<String, Value>>().await else {
                    continue;
                };
                let Some(meta) = normalize_metadata(&data) else {
                    continue;
                };
                let issuer = s(&meta, "issuer").unwrap_or_default().to_owned();
                if st.auth_server_url.is_none() && issuers_match(&issuer, &expected) {
                    expected = issuer.clone();
                }
                if issuer != expected {
                    return Err(auth_err(format!(
                        "Authorization server metadata issuer mismatch: {issuer} != {expected}"
                    )));
                }
                st.metadata_label = (true, st.auth_server_url.clone());
                st.metadata = Some(meta);
                break;
            }
            if !(300..500).contains(&status) {
                break;
            }
        }
        Ok(())
    }

    /// Scope per MCP priority, pinned to `oauth.scope` when configured.
    fn select_scope(&self, st: &mut ProviderState, www_auth: Option<&str>) -> Result<(), McpError> {
        let challenged = www_auth_field(www_auth, "scope");
        let joined = |m: &Map<String, Value>| {
            m.get("scopes_supported")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
        };
        let mut scope = challenged
            .clone()
            .or_else(|| st.prm.as_ref().and_then(joined))
            .or_else(|| st.metadata.as_ref().and_then(joined));
        if let (Some(sc), Some(meta)) = (&scope, &st.metadata)
            && meta
                .get("scopes_supported")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v == "offline_access"))
            && !sc.split_whitespace().any(|w| w == "offline_access")
        {
            scope = Some(format!("{sc} offline_access"));
        }
        if let Some(pinned) = s(&self.cfg, "scope") {
            let allowed: Vec<&str> = pinned.split_whitespace().collect();
            let demanded: Vec<&str> = challenged
                .as_deref()
                .unwrap_or("")
                .split_whitespace()
                .filter(|w| !allowed.contains(w))
                .collect();
            if !demanded.is_empty() {
                return Err(auth_err(format!(
                    "MCP server demands scopes outside the configured oauth.scope ({}); not requesting them. Add them to oauth.scope if you mean to grant them.",
                    demanded.join(" ")
                )));
            }
            scope = Some(pinned.to_owned());
        }
        st.scope = scope;
        Ok(())
    }

    /// `(redirect_uri, loopback port or 0, cimd url)` (`_configure_callback_port`).
    fn configure_callback(
        &self,
        st: &ProviderState,
    ) -> Result<(String, u16, Option<String>), McpError> {
        let pinned_loopback =
            s(&self.cfg, "client_id").is_some() && self.cfg.get("redirect_port").is_some();
        if let Some(uri) = &self.ui.redirect_uri
            && !pinned_loopback
        {
            return Ok((
                s(&self.cfg, "redirect_uri").unwrap_or(uri).to_owned(),
                0,
                None,
            ));
        }
        let (mut cached_uri, mut cached_port) = (None, None);
        for raw in st
            .client_info
            .as_ref()
            .and_then(|i| i.get("redirect_uris"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let Ok(u) = reqwest::Url::parse(raw) else {
                continue;
            };
            if cached_uri.is_none() && u.scheme() == "https" && u.host_str().is_some() {
                cached_uri = Some(raw.to_owned());
            }
            if cached_port.is_none()
                && u.scheme() == "http"
                && u.path() == "/callback"
                && matches!(u.host_str(), Some("127.0.0.1" | "localhost"))
            {
                cached_port = u.port();
            }
        }
        if let Some(uri) =
            cached_uri.filter(|_| s(&self.cfg, "redirect_uri").is_none() && !pinned_loopback)
        {
            return Ok((uri, 0, None));
        }
        let host = s(&self.cfg, "redirect_host")
            .unwrap_or("127.0.0.1")
            .to_owned();
        let cimd_url = s(&self.cfg, "client_metadata_url")
            .unwrap_or(CIMD_CLIENT_METADATA_URL)
            .to_owned();
        let server_declined = st.metadata.as_ref().is_some_and(|m| {
            m.get("client_id_metadata_document_supported") != Some(&Value::Bool(true))
        });
        let cimd_ineligible = self.cfg.get("cimd") == Some(&Value::Bool(false))
            || !valid_cimd_url(&cimd_url)
            || s(&self.cfg, "client_id").is_some()
            || s(&self.cfg, "client_secret").is_some()
            || s(&self.cfg, "client_name").is_some()
            || s(&self.cfg, "token_endpoint_auth_method").unwrap_or("none") != "none"
            || self.ui.callback.is_some()
            || s(&self.cfg, "redirect_uri").is_some()
            || self.cfg.get("redirect_port").is_some_and(|v| !v.is_null())
            || !matches!(host.as_str(), "127.0.0.1" | "localhost")
            || st.client_info.is_some()
            || self.storage.cimd_rejected()
            || server_declined;
        let (port, cimd) = match (!cimd_ineligible).then(pick_cimd_port).flatten() {
            Some(p) => (p, Some(cimd_url)),
            None => {
                let configured = self
                    .cfg
                    .get("redirect_port")
                    .and_then(|v| v.as_u64())
                    .filter(|p| *p > 0)
                    .map(|p| p as u16);
                let port = match configured.or(cached_port) {
                    Some(p) => p,
                    None => bind_reserved(0).ok_or_else(|| {
                        auth_err("failed to bind an ephemeral OAuth callback port")
                    })?,
                };
                (port, None)
            }
        };
        let uri = s(&self.cfg, "redirect_uri")
            .map(str::to_owned)
            .unwrap_or_else(|| format!("http://{host}:{port}/callback"));
        Ok((uri, port, cimd))
    }

    fn client_metadata(&self, redirect_uri: &str, scope: Option<&str>) -> Map<String, Value> {
        let method = s(&self.cfg, "token_endpoint_auth_method")
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if s(&self.cfg, "client_secret").is_some() {
                    "client_secret_post".into()
                } else {
                    "none".into()
                }
            });
        let mut m = Map::new();
        m.insert("redirect_uris".into(), json!([redirect_uri]));
        m.insert("token_endpoint_auth_method".into(), json!(method));
        m.insert(
            "grant_types".into(),
            json!(["authorization_code", "refresh_token"]),
        );
        m.insert("response_types".into(), json!(["code"]));
        if let Some(sc) = scope {
            m.insert("scope".into(), json!(sc));
        }
        m.insert(
            "client_name".into(),
            json!(s(&self.cfg, "client_name").unwrap_or("Hermes Agent")),
        );
        m.insert(
            "application_type".into(),
            json!(s(&self.cfg, "application_type").unwrap_or("native")),
        );
        m
    }

    /// Persist the configured `oauth.client_id` as the client record (`_maybe_preregister_client`).
    fn preregister(
        &self,
        st: &mut ProviderState,
        redirect_uri: &str,
        metadata: &Map<String, Value>,
    ) -> Result<(), McpError> {
        let Some((client_id, secret)) = self.configured_client() else {
            return Ok(());
        };
        let bound = self.storage.configured_client_issuer(&client_id);
        if let Some(existing) = &st.client_info
            && s(existing, "client_id") != Some(&client_id)
            && s(existing, "issuer").is_some()
        {
            return Ok(());
        }
        if let Some(existing) = &st.client_info
            && s(existing, "client_id").is_some_and(|old| {
                old != client_id || s(existing, "client_secret") != secret.as_deref()
            })
        {
            let _ = std::fs::remove_file(self.storage.tokens_path());
            let _ = std::fs::remove_file(self.storage.meta_path());
            warn!(
                "MCP OAuth '{}': configured OAuth client changed (client_id {:?} -> {client_id:?}); discarded tokens minted under \
                 the previous client. Re-authorize with: hermes mcp login {}",
                self.server,
                s(existing, "client_id"),
                self.server
            );
            st.tokens = None;
            st.metadata = None;
        }
        let mut info = Map::new();
        info.insert("client_id".into(), json!(client_id));
        info.insert("redirect_uris".into(), json!([redirect_uri]));
        for key in [
            "grant_types",
            "response_types",
            "token_endpoint_auth_method",
        ] {
            if let Some(v) = metadata.get(key) {
                info.insert(key.into(), v.clone());
            }
        }
        for key in ["client_secret", "client_name", "scope"] {
            if let Some(v) = s(&self.cfg, key) {
                info.insert(key.into(), json!(v));
            }
        }
        if let Some(b) = bound {
            info.insert("issuer".into(), json!(b));
        }
        let info = normalize_client_info(&info)
            .ok_or_else(|| auth_err("invalid configured OAuth client"))?;
        self.storage
            .write_configured_client_info(&info)
            .map_err(|e| auth_err(e.to_string()))?;
        st.client_info = Some(info);
        st.client_configured = true;
        Ok(())
    }

    async fn register(
        &self,
        st: &mut ProviderState,
        client_metadata: &Map<String, Value>,
        cimd_url: Option<&str>,
    ) -> Result<(), McpError> {
        if st.client_info.is_some() {
            return Ok(());
        }
        let discovered = st.metadata.as_ref().map(|_| {
            st.auth_server_url
                .clone()
                .unwrap_or_else(|| origin_of(&self.server_url))
        });
        if let Some(url) = cimd_url
            && st.metadata.as_ref().is_some_and(|m| {
                m.get("client_id_metadata_document_supported") == Some(&Value::Bool(true))
            })
        {
            debug!("Using URL-based client ID (CIMD): {url}");
            let mut info = Map::new();
            info.insert("client_id".into(), json!(url));
            info.insert("token_endpoint_auth_method".into(), json!("none"));
            info.insert(
                "redirect_uris".into(),
                client_metadata["redirect_uris"].clone(),
            );
            if let Some(d) = &discovered {
                info.insert("issuer".into(), json!(d));
            }
            let info = normalize_client_info(&info).expect("client_id present");
            self.storage
                .set_client_info(&info)
                .map_err(|e| auth_err(e.to_string()))?;
            st.client_info = Some(info);
            return Ok(());
        }
        let fallback_base = origin_of(&self.server_url);
        let endpoint = st
            .metadata
            .as_ref()
            .and_then(|m| s(m, "registration_endpoint"))
            .map(str::to_owned);
        let url = endpoint
            .clone()
            .unwrap_or_else(|| format!("{fallback_base}/register"));
        let resp = self
            .http
            .post(&url)
            .json(client_metadata)
            .send()
            .await
            .map_err(|e| auth_err(format!("Registration failed: {e}")))?;
        let status = resp.status().as_u16();
        if status != 200 && status != 201 {
            let text = resp.text().await.unwrap_or_default();
            let msg = format!("Registration failed: {status} {text}");
            return Err(auth_err(
                humanize_registration_error(&self.server, &msg, &self.server_url).unwrap_or(msg),
            ));
        }
        let mut body: Map<String, Value> = resp
            .json()
            .await
            .map_err(|e| auth_err(format!("Invalid registration response: {e}")))?;
        body.remove("issuer");
        let mut info = normalize_client_info(&body)
            .ok_or_else(|| auth_err("Invalid registration response: missing client_id"))?;
        let method = info
            .get("token_endpoint_auth_method")
            .and_then(Value::as_str);
        if !matches!(
            method,
            None | Some("none" | "client_secret_post" | "client_secret_basic")
        ) {
            return Err(auth_err(format!(
                "Authorization server registered the client with unsupported token_endpoint_auth_method {method:?}"
            )));
        }
        if matches!(method, Some("client_secret_post" | "client_secret_basic"))
            && s(&info, "client_secret").is_none()
        {
            return Err(auth_err(format!(
                "Authorization server registered the client for {method:?} but issued no client_secret"
            )));
        }
        if let Some(d) = discovered.filter(|d| endpoint.is_some() || origin_of(d) == fallback_base)
        {
            info.insert("issuer".into(), json!(d));
        }
        TokenStorage::coerce_secret_auth_method(&mut info);
        self.storage
            .set_client_info(&info)
            .map_err(|e| auth_err(e.to_string()))?;
        st.client_info = Some(info);
        Ok(())
    }

    async fn announce(&self, url: &str, port: u16) -> Result<(), McpError> {
        if let Some(publish) = &self.ui.on_authorization_url {
            return publish(url.to_owned()).await.map_err(auth_err);
        }
        if !self.ui.is_interactive() {
            return Err(non_interactive(
                "MCP OAuth requires browser authorization but no interactive session is available (non-interactive/background context).",
            ));
        }
        eprintln!(
            "\n  MCP OAuth: authorization required.\n  Open this URL in your browser:\n\n    {url}\n"
        );
        let ssh = std::env::var_os("SSH_CLIENT").is_some() || std::env::var_os("SSH_TTY").is_some();
        if ssh && port != 0 {
            eprintln!(
                "  Remote session detected. After you authorize, the provider redirects to\n    http://127.0.0.1:{port}/callback\n  \
                 which only the listener on THIS machine can receive. Forward the port first in a separate terminal:\n    \
                 ssh -N -L {port}:127.0.0.1:{port} <user>@<this-host>\n"
            );
        }
        let note = if ssh || !can_open_browser() {
            "Headless environment detected — open the URL manually."
        } else if open_browser(url) {
            "Browser opened automatically."
        } else {
            "Could not open browser — please open the URL manually."
        };
        eprintln!("  ({note})\n");
        Ok(())
    }

    /// Authorization-code + PKCE leg (`_perform_authorization_code_grant` + token exchange).
    async fn authorize(
        &self,
        st: &mut ProviderState,
        redirect_uri: &str,
        port: u16,
        cimd_url: Option<&str>,
    ) -> Result<(), McpError> {
        let grants: Vec<&str> = st
            .client_info
            .as_ref()
            .and_then(|i| i.get("grant_types"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if s(&self.cfg, "flow") == Some("device")
            || (grants.contains(&DEVICE_GRANT) && !grants.contains(&"authorization_code"))
        {
            return Err(auth_err(
                "MCP device authorization requires `hermes mcp login <server> --flow device`; background reconnects cannot start a device login",
            ));
        }
        if self.ui.callback.is_none()
            && self.ui.on_authorization_url.is_none()
            && !self.ui.is_interactive()
        {
            return Err(non_interactive(
                "OAuth callback requires an interactive session but none is available (non-interactive/background context); skipping browser authorization without binding a callback listener.",
            ));
        }
        let info = st
            .client_info
            .clone()
            .ok_or_else(|| auth_err("No client info available for authorization"))?;
        let verifier: String = random_bytes::<96>()
            .iter()
            .map(|b| {
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~"
                    [(*b as usize) % 66] as char
            })
            .chain(random_bytes::<32>().iter().map(|b| {
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~"
                    [(*b as usize) % 66] as char
            }))
            .collect();
        let challenge = {
            use sha2::Digest;
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(sha2::Sha256::digest(verifier.as_bytes()))
        };
        let state = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<32>());
        let endpoint = st
            .metadata
            .as_ref()
            .and_then(|m| s(m, "authorization_endpoint"))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}/authorize", origin_of(&self.server_url)));
        let mut params: Vec<(String, String)> = vec![
            ("response_type".into(), "code".into()),
            (
                "client_id".into(),
                s(&info, "client_id").unwrap_or("").into(),
            ),
            ("redirect_uri".into(), redirect_uri.into()),
            ("state".into(), state.clone()),
            ("code_challenge".into(), challenge),
            ("code_challenge_method".into(), "S256".into()),
            ("resource".into(), self.resource(st)),
        ];
        if let Some(sc) = &st.scope {
            params.push(("scope".into(), sc.clone()));
            if sc.split_whitespace().any(|w| w == "offline_access") {
                params.push(("prompt".into(), "consent".into()));
            }
        }
        if st
            .issuer()
            .as_deref()
            .and_then(|i| reqwest::Url::parse(i).ok())
            .and_then(|u| u.host_str().map(str::to_owned))
            .as_deref()
            == Some("accounts.google.com")
        {
            params.push(("access_type".into(), "offline".into()));
        }
        let pairs: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let sep = if endpoint.contains('?') { '&' } else { '?' };
        let url = format!("{endpoint}{sep}{}", form_encode(&pairs));
        let timeout = Duration::from_secs_f64(crate::config::safe_numeric(
            self.cfg.get("timeout").or(Some(&json!(300))),
            300.0,
            1.0,
        ));
        self.announce(&url, port).await?;
        let result = match &self.ui.callback {
            Some(cb) if port == 0 => cb()
                .await
                .map_err(|e| auth_err(format!("OAuth authorization failed: {e}")))?,
            _ => wait_for_callback(port, timeout, cimd_url).await?,
        };
        if result.state.as_deref() != Some(state.as_str()) {
            return Err(auth_err(format!(
                "State parameter mismatch: {:?} != {state}",
                result.state
            )));
        }
        let issuer = st
            .metadata
            .as_ref()
            .and_then(|m| s(m, "issuer"))
            .map(str::to_owned);
        match (&result.iss, &issuer) {
            (Some(iss), Some(expected)) if iss != expected => {
                return Err(auth_err(format!(
                    "Authorization response iss mismatch: {iss} != {expected}"
                )));
            }
            (Some(iss), None) => {
                return Err(auth_err(format!(
                    "Authorization response iss mismatch: {iss} != None"
                )));
            }
            (None, Some(expected))
                if st
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("authorization_response_iss_parameter_supported"))
                    == Some(&Value::Bool(true))
                    && expected.trim_end_matches('/') != "https://api.figma.com" =>
            {
                return Err(auth_err(
                    "Authorization response missing iss parameter advertised by the authorization server",
                ));
            }
            _ => {}
        }
        let form = vec![
            ("grant_type".into(), "authorization_code".into()),
            ("code".into(), result.code.clone()),
            ("redirect_uri".into(), redirect_uri.into()),
            (
                "client_id".into(),
                s(&info, "client_id").unwrap_or("").into(),
            ),
            ("code_verifier".into(), verifier),
            ("resource".into(), self.resource(st)),
        ];
        let resp = self.post_token(st, form).await?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let text = resp.text().await.unwrap_or_default();
            let stripped = regex::Regex::new(r"<[^>]+>")
                .expect("regex")
                .replace_all(&text, " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if text.contains("invalid_client") && !st.client_configured {
                self.storage.poison_client_registration();
            }
            let excerpt: String = stripped.chars().take(200).collect();
            return Err(auth_err(
                format!(
                    "Token exchange failed ({status}): {}",
                    sanitize_error(&excerpt)
                )
                .trim_end_matches(": ")
                .to_owned(),
            ));
        }
        let body: Map<String, Value> = resp
            .json()
            .await
            .map_err(|_| auth_err("Invalid token response"))?;
        let mut tokens =
            OAuthToken::from_json(&body).ok_or_else(|| auth_err("Invalid token response"))?;
        if tokens.scope.is_none() {
            tokens.scope = st.scope.clone();
        }
        self.store_tokens(st, tokens)?;
        if let Some(meta) = st.metadata.clone() {
            let (known, server) = st.metadata_label.clone();
            let _ = self
                .storage
                .save_oauth_metadata(&meta, server.as_deref(), known);
        }
        if st.client_configured
            && let Some((client_id, _)) = self.configured_client()
            && let Some(issuer) = st
                .auth_server_url
                .clone()
                .or_else(|| Some(origin_of(&self.server_url)))
        {
            self.storage
                .bind_configured_client(&client_id, &issuer)
                .await?;
        }
        Ok(())
    }

    async fn full_flow(
        &self,
        st: &mut ProviderState,
        www_auth: Option<&str>,
    ) -> Result<(), McpError> {
        self.init(st).await?;
        self.discover(st, www_auth).await?;
        self.select_scope(st, www_auth)?;
        let (redirect_uri, port, cimd) = self.configure_callback(st)?;
        let metadata = self.client_metadata(&redirect_uri, st.scope.as_deref());
        self.preregister(st, &redirect_uri, &metadata)?;
        self.register(st, &metadata, cimd.as_deref()).await?;
        let result = self
            .authorize(st, &redirect_uri, port, cimd.as_deref())
            .await;
        if result.is_err()
            && cimd.is_some()
            && st.client_info.as_ref().and_then(|i| s(i, "client_id")) == cimd.as_deref()
        {
            debug!("CIMD flow failed for '{}'", self.server);
        }
        result
    }

    /// A 401 answered by the resource: refresh, or run the full browser flow (interactive only).
    pub async fn on_unauthorized(&self, www_authenticate: Option<&str>) -> Result<(), McpError> {
        let mut st = self.state.lock().await;
        if self.storage.credential_stamp() != st.stamp {
            st.initialized = false;
            self.init(&mut st).await?;
            if st.token_valid() {
                return Ok(());
            }
        }
        if st.can_refresh() && self.refresh(&mut st).await? {
            return Ok(());
        }
        self.full_flow(&mut st, www_authenticate).await
    }

    /// Sign in even when the server never challenges (`hermes mcp login`, `request_authorization`).
    pub async fn login(&self) -> Result<(), McpError> {
        let mut st = self.state.lock().await;
        st.initialized = false;
        self.full_flow(&mut st, None).await
    }

    /// RFC 8628 device login (`flows.py::login_device`).
    pub async fn login_device(&self) -> Result<(), McpError> {
        let mut st = self.state.lock().await;
        st.initialized = false;
        self.init(&mut st).await?;
        // Discovery: PRM, then the first advertised server that supports device login.
        let mut prm_server: Vec<Option<String>> = vec![None];
        for url in prm_discovery_urls(None, &self.server_url) {
            let Ok(resp) = self.get(&url).await else {
                continue;
            };
            if resp.status().as_u16() != 200 {
                continue;
            }
            let Ok(prm) = resp.json::<Map<String, Value>>().await else {
                continue;
            };
            let servers: Vec<String> = prm
                .get("authorization_servers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if !servers.is_empty() {
                if let Some(declared) = s(&prm, "resource")
                    && !resource_allowed(&resource_url(&self.server_url), declared)
                {
                    return Err(auth_err(format!(
                        "Protected resource {declared} does not match expected {}",
                        resource_url(&self.server_url)
                    )));
                }
                prm_server = servers.into_iter().map(Some).collect();
                st.prm = Some(prm);
                break;
            }
        }
        let mut failures = Vec::new();
        for asu in prm_server {
            match self.device_metadata(asu.as_deref()).await {
                Ok(meta) => {
                    st.auth_server_url = asu.clone();
                    st.metadata_label = (true, asu);
                    st.metadata = Some(meta);
                    break;
                }
                Err(e) => failures.push((asu, e)),
            }
        }
        if st.metadata.is_none() {
            return Err(if failures.len() == 1 {
                failures.remove(0).1
            } else {
                auth_err(format!(
                    "No advertised authorization server supports device login: {}",
                    failures
                        .iter()
                        .map(|(u, e)| format!("{}: {e}", u.as_deref().unwrap_or("None")))
                        .collect::<Vec<_>>()
                        .join("; ")
                ))
            });
        }
        let meta = st.metadata.clone().expect("metadata");
        // Registration: the configured client, else DCR with the device grant.
        let redirect = format!(
            "http://{}:{}/callback",
            s(&self.cfg, "redirect_host").unwrap_or("127.0.0.1"),
            self.cfg
                .get("redirect_port")
                .and_then(Value::as_u64)
                .unwrap_or(8420)
        );
        let mut metadata = self.client_metadata(&redirect, s(&self.cfg, "scope"));
        metadata.insert("grant_types".into(), json!([DEVICE_GRANT, "refresh_token"]));
        metadata.insert("response_types".into(), json!([]));
        let issuer = st.auth_server_url.clone().unwrap_or_else(|| {
            let origin = origin_of(&self.server_url);
            match s(&meta, "issuer") {
                Some(i) if origin_of(i) != origin => i.to_owned(),
                _ => origin,
            }
        });
        let mut data = if let Some((client_id, secret)) = self.configured_client() {
            let mut d = metadata.clone();
            d.insert("client_id".into(), json!(client_id));
            if let Some(sec) = secret {
                d.insert("client_secret".into(), json!(sec));
            }
            d
        } else {
            let endpoint = s(&meta, "registration_endpoint").ok_or_else(|| auth_err("Server has no registration endpoint; configure oauth.client_id (and client_secret if required)"))?;
            let resp = self
                .http
                .post(endpoint)
                .json(&metadata)
                .send()
                .await
                .map_err(|_| auth_err("Device OAuth network request failed"))?;
            payload(resp, "Client registration").await?
        };
        data.insert("issuer".into(), json!(issuer));
        let mut info = normalize_client_info(&data)
            .ok_or_else(|| auth_err("Device OAuth response has invalid fields"))?;
        TokenStorage::coerce_secret_auth_method(&mut info);
        st.client_info = Some(info.clone());
        // Device authorization.
        let resource = self.resource(&st);
        let mut form = vec![
            (
                "client_id".to_owned(),
                s(&info, "client_id").unwrap_or("").to_owned(),
            ),
            ("resource".to_owned(), resource.clone()),
        ];
        if let Some(sc) = s(&self.cfg, "scope") {
            form.push(("scope".into(), sc.into()));
        }
        let basic = self.token_auth(&st, &mut form)?;
        let pairs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let mut rb = self
            .http
            .post(s(&meta, "device_authorization_endpoint").unwrap_or(""))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form_encode(&pairs));
        if let Some(b) = basic {
            rb = rb.header("Authorization", b);
        }
        let authz = payload(
            rb.send()
                .await
                .map_err(|_| auth_err("Device OAuth network request failed"))?,
            "Device authorization",
        )
        .await?;
        for key in ["device_code", "user_code", "verification_uri"] {
            if s(&authz, key).is_none() {
                return Err(auth_err(format!("Device authorization is missing {key}")));
            }
        }
        let positive = |v: Option<&Value>, label: &str, default: f64| -> Result<f64, McpError> {
            let f = v
                .map_or(Some(default), |v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(f64::NAN);
            if f.is_finite() && f > 0.0 {
                Ok(f)
            } else {
                Err(auth_err(format!(
                    "Device authorization has invalid {label}"
                )))
            }
        };
        let mut interval = positive(authz.get("interval"), "interval", 5.0)?;
        let expires = positive(authz.get("expires_in"), "expires_in", f64::NAN)?;
        let deadline = Instant::now()
            + Duration::from_secs_f64(expires.min(positive(
                self.cfg.get("timeout"),
                "timeout",
                300.0,
            )?));
        eprintln!(
            "\n  MCP OAuth: open {} on any device.\n  Code: {}\n  Waiting for approval...\n",
            s(&authz, "verification_uri").unwrap_or(""),
            s(&authz, "user_code").unwrap_or("")
        );
        let tokens = loop {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64();
            if remaining <= interval {
                return Err(auth_err(
                    "Device authorization expired before approval; run login again",
                ));
            }
            tokio::time::sleep(Duration::from_secs_f64(interval)).await;
            let form = vec![
                (
                    "client_id".to_owned(),
                    s(&info, "client_id").unwrap_or("").to_owned(),
                ),
                (
                    "device_code".to_owned(),
                    s(&authz, "device_code").unwrap_or("").to_owned(),
                ),
                ("grant_type".to_owned(), DEVICE_GRANT.to_owned()),
                ("resource".to_owned(), resource.clone()),
            ];
            let resp = match self.post_token(&st, form).await {
                Ok(r) => r,
                Err(_) => {
                    interval *= 2.0;
                    continue;
                }
            };
            let status = resp.status().as_u16();
            if (200..300).contains(&status) {
                let body = payload(resp, "Device token").await?;
                let mut t = OAuthToken::from_json(&body)
                    .ok_or_else(|| auth_err("Device OAuth response has invalid fields"))?;
                if t.access_token.is_empty() {
                    return Err(auth_err("Device token response has no access token"));
                }
                if t.scope.is_none() {
                    t.scope = s(&self.cfg, "scope").map(str::to_owned);
                }
                break t;
            }
            let error = resp
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned));
            match error.as_deref() {
                Some("authorization_pending") => continue,
                Some("slow_down") => {
                    interval += 5.0;
                    continue;
                }
                Some(e @ ("access_denied" | "expired_token")) => {
                    return Err(auth_err(format!("Device authorization failed: {e}")));
                }
                _ => {
                    return Err(auth_err(format!(
                        "Device authorization failed: HTTP {status}"
                    )));
                }
            }
        };
        let previous = self.storage.snapshot();
        let persisted = (|| -> std::io::Result<()> {
            self.storage.set_client_info(&info)?;
            let (known, server) = st.metadata_label.clone();
            self.storage
                .save_oauth_metadata(&meta, server.as_deref(), known)?;
            Ok(())
        })();
        if let Err(e) = persisted.and_then(|_| {
            self.storage.bind_issuer(st.issuer().as_deref());
            self.storage.set_tokens(&tokens)
        }) {
            self.storage.restore(&previous);
            return Err(auth_err(e.to_string()));
        }
        st.set_tokens(tokens);
        st.stamp = self.storage.credential_stamp();
        if let Some((client_id, secret)) = self.configured_client()
            && s(&info, "client_id") == Some(client_id.as_str())
            && s(&info, "client_secret") == secret.as_deref()
        {
            self.storage
                .bind_configured_client(&client_id, &issuer)
                .await?;
        }
        Ok(())
    }

    async fn device_metadata(
        &self,
        auth_server_url: Option<&str>,
    ) -> Result<Map<String, Value>, McpError> {
        for url in asm_discovery_urls(auth_server_url, &self.server_url) {
            let resp = self.get(&url).await?;
            if resp.status().as_u16() == 404 {
                continue;
            }
            let data = payload(resp, "OAuth metadata").await?;
            if s(&data, "device_authorization_endpoint").is_none() {
                return Err(auth_err(
                    "Server does not advertise device authorization; use --flow browser if supported",
                ));
            }
            let meta = normalize_metadata(&data)
                .ok_or_else(|| auth_err("Device OAuth response has invalid fields"))?;
            if let Some(expected) = auth_server_url.map(|e| e.trim_end_matches('/'))
                && s(&meta, "issuer").map(|i| i.trim_end_matches('/')) != Some(expected)
                && s(&meta, "issuer").map(origin_of) != Some(origin_of(expected))
            {
                return Err(auth_err(format!(
                    "Authorization server metadata issuer mismatch: {} != {expected}",
                    s(&meta, "issuer").unwrap_or("")
                )));
            }
            if let Some(grants) = meta.get("grant_types_supported").and_then(Value::as_array)
                && !grants.iter().any(|g| g == DEVICE_GRANT)
            {
                return Err(auth_err("Server does not advertise the device_code grant"));
            }
            return Ok(meta);
        }
        Err(auth_err("No OAuth authorization server metadata found"))
    }
}

async fn payload(resp: reqwest::Response, label: &str) -> Result<Map<String, Value>, McpError> {
    let status = resp.status().as_u16();
    let data: Value = resp
        .json()
        .await
        .map_err(|_| auth_err(format!("{label}: invalid JSON response")))?;
    let Value::Object(map) = data else {
        return Err(auth_err(format!("{label}: expected a JSON object")));
    };
    if !(200..300).contains(&status) {
        return Err(auth_err(format!("{label} failed (HTTP {status})")));
    }
    Ok(map)
}

fn can_open_browser() -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        return true;
    }
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

fn open_browser(url: &str) -> bool {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_rejects_non_http_endpoints() {
        let meta = |auth: &str| {
            serde_json::json!({
                "issuer": "https://as.example",
                "authorization_endpoint": auth,
                "token_endpoint": "https://as.example/token",
            })
            .as_object()
            .unwrap()
            .clone()
        };
        assert!(normalize_metadata(&meta("https://as.example/authorize")).is_some());
        for bad in [
            "javascript:alert(1)//",
            "file:///etc/passwd",
            "data:text/html,x",
            "nope",
        ] {
            assert!(normalize_metadata(&meta(bad)).is_none(), "{bad}");
        }
    }

    #[test]
    fn filenames_issuers_and_resources() {
        assert_eq!(safe_filename("my server/../x"), "my_server____x");
        assert_eq!(safe_filename("__"), "default");
        assert!(issuers_match("https://as.example", "https://as.example/"));
        assert!(!issuers_match(
            "https://as.example/a",
            "https://as.example/a/"
        ));
        assert!(resource_allowed(
            "https://mcp.example/mcp/x",
            "https://mcp.example/mcp"
        ));
        assert!(!resource_allowed(
            "https://mcp.example/other",
            "https://mcp.example/mcp"
        ));
        assert_eq!(
            prm_discovery_urls(Some("https://m/x"), "https://mcp.example/mcp"),
            vec![
                "https://m/x",
                "https://mcp.example/.well-known/oauth-protected-resource/mcp",
                "https://mcp.example/.well-known/oauth-protected-resource"
            ]
        );
        assert_eq!(
            asm_discovery_urls(Some("https://as.example/tenant/"), "https://x").len(),
            3
        );
        assert_eq!(
            www_auth_field(
                Some(r#"Bearer resource_metadata="https://a/b", scope=read"#),
                "scope"
            )
            .as_deref(),
            Some("read")
        );
    }

    #[test]
    fn redirect_query_parsing() {
        let parsed = parse_redirect_query("code=c1&state=s1&iss=https%3A%2F%2Fas.example");
        assert_eq!(parsed["code"], "c1");
        assert_eq!(parsed["state"], "s1");
        assert_eq!(parsed["iss"], "https://as.example");
    }

    #[test]
    fn figma_defaults_and_registration_hints() {
        let mut cfg = Map::new();
        apply_provider_defaults(&mut cfg, "figma", "https://mcp.figma.com/mcp");
        assert_eq!(cfg["client_name"], "Claude Code");
        assert_eq!(cfg["scope"], "mcp:connect");
        assert!(
            humanize_registration_error(
                "g",
                "Registration failed: 404 Not Found /register",
                "https://x"
            )
            .unwrap()
            .contains("does not support automatic client registration")
        );
        assert!(
            humanize_registration_error("g", "Registration failed: 403 Forbidden", "https://x")
                .unwrap()
                .contains("only allows pre-approved OAuth clients")
        );
        assert!(humanize_registration_error("g", "timeout", "https://x").is_none());
        assert!(valid_cimd_url(CIMD_CLIENT_METADATA_URL));
        assert!(!valid_cimd_url("https://example.com/"));
        assert!(!valid_cimd_url("http://example.com/a.json"));
    }

    #[tokio::test]
    async fn storage_round_trip_issuer_binding_and_fence() {
        let home = tempfile::tempdir().unwrap();
        let storage = TokenStorage::new(home.path(), "billing");
        storage.bind_issuer(Some("https://as.example"));
        let tok = OAuthToken {
            access_token: "at-1".into(),
            token_type: "Bearer".into(),
            expires_in: Some(3600),
            scope: None,
            refresh_token: Some("rt-1".into()),
        };
        storage.set_tokens(&tok).unwrap();
        let mut info = Map::new();
        info.insert("client_id".into(), json!("cid-1"));
        info.insert(
            "redirect_uris".into(),
            json!(["http://127.0.0.1:8000/callback"]),
        );
        info.insert("token_endpoint_auth_method".into(), json!("none"));
        storage.set_client_info(&info).unwrap();

        let fresh = TokenStorage::new(home.path(), "billing");
        let loaded = fresh.get_tokens().unwrap().unwrap();
        assert_eq!(loaded.access_token, "at-1");
        assert!(loaded.expires_in.unwrap() > 3500);
        assert_eq!(
            fresh.loaded_issuer.lock().unwrap().as_deref(),
            Some("https://as.example")
        );
        assert_eq!(
            fresh.get_client_info().unwrap().unwrap()["client_id"],
            "cid-1"
        );

        let fence = acquire_refresh_fence(&storage.tokens_path(), Duration::from_secs(2))
            .await
            .unwrap();
        assert!(
            acquire_refresh_fence(&storage.tokens_path(), Duration::ZERO)
                .await
                .is_err()
        );
        drop(fence);
        assert!(
            acquire_refresh_fence(&storage.tokens_path(), Duration::ZERO)
                .await
                .is_ok()
        );

        std::fs::write(storage.tokens_path(), "{corrupt-json").unwrap();
        assert!(
            TokenStorage::new(home.path(), "billing")
                .get_tokens()
                .unwrap()
                .is_none()
        );
        remove_oauth_tokens(home.path(), "billing");
        assert!(
            TokenStorage::new(home.path(), "billing")
                .get_tokens()
                .unwrap()
                .is_none()
        );

        // A path that exists but cannot be read fails closed instead of reading as signed out.
        std::fs::create_dir_all(storage.tokens_path()).unwrap();
        assert!(storage.get_tokens().is_err());
        std::fs::remove_dir(storage.tokens_path()).unwrap();
    }

    #[test]
    fn client_info_placeholders_and_secret_coercion() {
        let home = tempfile::tempdir().unwrap();
        let storage = TokenStorage::new(home.path(), "s");
        let mut data = Map::new();
        data.insert("client_id".into(), json!("c"));
        data.insert("client_secret".into(), json!("sec"));
        data.insert("contacts".into(), Value::Null);
        data.insert("unknown".into(), json!(1));
        storage.write_configured_client_info(&data).unwrap();
        let raw: Value =
            serde_json::from_slice(&std::fs::read(storage.client_info_path()).unwrap()).unwrap();
        assert_eq!(raw["hermes_configured"], true);
        assert!(raw.get("unknown").is_none());
        let info = storage.get_client_info().unwrap().unwrap();
        assert_eq!(info["token_endpoint_auth_method"], "client_secret_post");
        assert!(*storage.loaded_client_configured.lock().unwrap());
    }
}
