//! Gateway control socket (upstream `gateway/control_socket.py`): one JSON line in, one line out,
//! at `<home>/gateway.sock` (or a short private fallback named by `gateway.sock.path`; Windows
//! named pipe `\\.\pipe\hermes-gateway-<sha256(home)[:16]>`). Verbs: `identify`, `status`,
//! `session-ticket` (same-uid peers only), plus owner-registered extras.

use crate::tickets::{DASHBOARD_LOGIN, TicketStore};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// `CONTROL_PROTOCOL_VERSION`.
pub const CONTROL_PROTOCOL_VERSION: i64 = 1;
/// `gateway.sock`.
pub const SOCKET_FILENAME: &str = "gateway.sock";
/// `gateway.sock.path`.
pub const POINTER_FILENAME: &str = "gateway.sock.path";
const MAX_UNIX_PATH: usize = 100;
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
/// Client/server line timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

/// `sha256(normcase(resolve(home)))[:16]`.
pub fn home_hash(home: &Path) -> String {
    let p = crate::status::canonical_home(home)
        .to_string_lossy()
        .into_owned();
    let p = if cfg!(windows) { p.to_lowercase() } else { p };
    Sha256::digest(p.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Per-home Windows named pipe.
pub fn windows_pipe_name(home: &Path) -> String {
    format!(r"\\.\pipe\hermes-gateway-{}", home_hash(home))
}

fn fits_sun_path(p: &Path) -> bool {
    p.to_string_lossy().len() <= MAX_UNIX_PATH
}

fn private_runtime_dir() -> Option<PathBuf> {
    let raw = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let p = PathBuf::from(raw);
    if !p.is_absolute() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(&p).ok()?;
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        (m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0).then_some(p)
    }
    #[cfg(not(unix))]
    Some(p)
}

fn fallback_socket_path(home: &Path) -> PathBuf {
    let name = format!("hermes-gw-{}/control.sock", home_hash(home));
    let mut c: Vec<PathBuf> = private_runtime_dir()
        .map(|r| r.join(&name))
        .into_iter()
        .collect();
    c.push(std::env::temp_dir().join(&name));
    if !cfg!(windows) {
        c.push(PathBuf::from("/tmp").join(&name));
    }
    c.iter()
        .find(|p| fits_sun_path(p))
        .cloned()
        .unwrap_or_else(|| c[0].clone())
}

/// `(bind_path, pointer_file)`; the pointer is set only for the short fallback.
pub fn resolve_server_socket_path(home: &Path) -> (PathBuf, Option<PathBuf>) {
    let direct = home.join(SOCKET_FILENAME);
    if fits_sun_path(&direct) {
        (direct, None)
    } else {
        (
            fallback_socket_path(home),
            Some(home.join(POINTER_FILENAME)),
        )
    }
}

/// Socket a client should connect to, or `None`.
pub fn resolve_client_socket_path(home: &Path) -> Option<PathBuf> {
    let direct = home.join(SOCKET_FILENAME);
    if direct.exists() {
        return Some(direct);
    }
    let pointer = home.join(POINTER_FILENAME);
    let target = hermes_core::fsutil::read_utf8_sig(&pointer)
        .ok()?
        .trim()
        .to_string();
    (!target.is_empty() && Path::new(&target).exists()).then(|| PathBuf::from(target))
}

/// Extra verb handler: params → result.
pub type VerbHandler = Arc<dyn Fn(&Map<String, Value>) -> Result<Value, String> + Send + Sync>;

/// What the server answers.
#[derive(Clone)]
pub struct ControlState {
    pub home: PathBuf,
    /// `identify` answer.
    pub identify: Arc<dyn Fn() -> Map<String, Value> + Send + Sync>,
    /// `status` answer (runtime status snapshot).
    pub status: Arc<dyn Fn() -> Map<String, Value> + Send + Sync>,
    pub tickets: Option<Arc<TicketStore>>,
    pub verbs: HashMap<String, VerbHandler>,
}

fn now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

impl ControlState {
    /// One request line → one response line (never fails; upstream `handle_request_line`).
    pub fn handle_request_line(&self, raw: &[u8], peer_subject: Option<&str>) -> Vec<u8> {
        let mut request_id = Value::Null;
        let response = match serde_json::from_slice::<Value>(raw) {
            Ok(Value::Object(req)) => {
                request_id = req.get("id").cloned().unwrap_or(Value::Null);
                let verb = req.get("verb").and_then(Value::as_str).unwrap_or("");
                match verb {
                    "identify" => ok(Value::Object((self.identify)())),
                    "status" => {
                        let mut m = (self.status)();
                        m.insert("protocol".into(), json!(CONTROL_PROTOCOL_VERSION));
                        m.insert("answered_at".into(), json!(now_f64()));
                        m.insert("answering_pid".into(), json!(std::process::id()));
                        ok(Value::Object(m))
                    }
                    "session-ticket" => match self.session_ticket(&req, peer_subject) {
                        Ok(v) => ok(v),
                        Err(e) => err(&format!("PermissionError: {e}")),
                    },
                    v => match self.verbs.get(v) {
                        Some(h) => {
                            let params = req
                                .get("params")
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_default();
                            match h(&params) {
                                Ok(r) => ok(r),
                                Err(e) => err(&e),
                            }
                        }
                        None => {
                            let mut supported: Vec<&str> = ["identify", "status"]
                                .into_iter()
                                .chain(self.verbs.keys().map(String::as_str))
                                .collect();
                            supported.sort();
                            json!({"ok": false, "error": format!("unknown verb: {}", py_repr(v)),
                                "protocol": CONTROL_PROTOCOL_VERSION, "supported_verbs": supported})
                        }
                    },
                }
            }
            Ok(_) => err("ValueError: request must be a JSON object"),
            Err(e) => err(&format!("JSONDecodeError: {e}")),
        };
        let mut response = response;
        if !request_id.is_null() {
            response["id"] = request_id.clone();
        }
        let mut encoded = serde_json::to_vec(&response).unwrap_or_else(|_| {
            br#"{"ok": false, "error": "response serialization failed"}"#.to_vec()
        });
        if encoded.len() > MAX_RESPONSE_BYTES {
            let mut tl = json!({"ok": false, "error": "response_too_large", "code": "response_too_large",
                "limit": MAX_RESPONSE_BYTES, "protocol": CONTROL_PROTOCOL_VERSION});
            if request_id.is_string() || request_id.is_i64() {
                tl["id"] = request_id;
            }
            encoded = tl.to_string().into_bytes();
        }
        encoded.push(b'\n');
        encoded
    }

    fn session_ticket(
        &self,
        req: &Map<String, Value>,
        peer: Option<&str>,
    ) -> Result<Value, String> {
        let (Some(peer), Some(store)) = (peer, self.tickets.as_ref()) else {
            return Err("authenticated runtime bootstrap unavailable".into());
        };
        if req
            .keys()
            .any(|k| !matches!(k.as_str(), "protocol" | "verb" | "id" | "params"))
            || req.get("protocol").and_then(Value::as_i64) != Some(1)
        {
            return Err("invalid bootstrap envelope".into());
        }
        let p = req
            .get("params")
            .and_then(Value::as_object)
            .ok_or("invalid bootstrap parameters")?;
        let allowed = [
            "profile_id",
            "instance_id",
            "purpose",
            "scope",
            "subject",
            "restart_wait",
            "via",
        ];
        if !["profile_id", "instance_id", "purpose"]
            .iter()
            .all(|k| p.contains_key(*k))
            || p.keys().any(|k| !allowed.contains(&k.as_str()))
            || p.get("restart_wait").is_some_and(|v| v != "refuse")
            || p.get("via").is_some_and(|v| v != DASHBOARD_LOGIN)
        {
            return Err("invalid bootstrap parameters".into());
        }
        let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
        if s("instance_id") != store.instance_id {
            return Err("stale runtime instance".into());
        }
        let subject = match p.get("subject") {
            None => peer.to_string(),
            Some(Value::String(sub))
                if !sub.is_empty() && sub.len() <= 256 && sub.starts_with("auth:v1:") =>
            {
                sub.clone()
            }
            Some(_) => return Err("invalid bootstrap subject".into()),
        };
        let scope = p.get("scope").and_then(Value::as_str).unwrap_or("profile");
        let ticket = store
            .mint(
                s("profile_id"),
                &subject,
                s("purpose"),
                scope,
                p.contains_key("restart_wait"),
                p.get("via").and_then(Value::as_str),
            )
            .map_err(|e| e.to_string())?;
        Ok(
            json!({"ticket": ticket, "expires_in_seconds": 30, "instance_id": store.instance_id,
            "profile_id": s("profile_id"), "runtime_protocol": 1}),
        )
    }
}

fn py_repr(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn ok(result: Value) -> Value {
    json!({"ok": true, "protocol": CONTROL_PROTOCOL_VERSION, "result": result})
}

fn err(e: &str) -> Value {
    json!({"ok": false, "error": e, "protocol": CONTROL_PROTOCOL_VERSION})
}

/// The running listener; dropping it stops serving and removes the socket/pointer.
pub struct ControlServer {
    task: tokio::task::JoinHandle<()>,
    files: Vec<PathBuf>,
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.task.abort();
        for f in &self.files {
            let _ = std::fs::remove_file(f);
        }
        if let Some(sock) = self.files.first()
            && let Some(dir) = sock.parent()
            && dir
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("hermes-gw-"))
        {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

#[cfg(unix)]
fn peer_subject(stream: &tokio::net::UnixStream, home: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    let meta = std::fs::symlink_metadata(home).ok()?;
    if !meta.is_dir() || meta.uid() != me || meta.mode() & 0o002 != 0 {
        return None;
    }
    let cred = stream.peer_cred().ok()?;
    (cred.uid() == me).then(|| format!("uid:{}", cred.uid()))
}

impl ControlServer {
    /// Bind and serve (call after winning the PID-file claim).
    #[cfg(unix)]
    pub fn start(state: ControlState) -> io::Result<ControlServer> {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let home = crate::status::canonical_home(&state.home);
        let (bind, pointer) = resolve_server_socket_path(&home);
        if let Some(dir) = bind.parent().filter(|_| pointer.is_some()) {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        if std::fs::symlink_metadata(&bind).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "control socket cannot be a symlink",
            ));
        }
        let _ = std::fs::remove_file(&bind);
        let listener = tokio::net::UnixListener::bind(&bind)?;
        std::fs::set_permissions(&bind, std::fs::Permissions::from_mode(0o600))?;
        let mut files = vec![bind.clone()];
        if let Some(p) = pointer {
            hermes_core::fsutil::atomic_write(
                &p,
                bind.to_string_lossy().as_bytes(),
                hermes_core::fsutil::Mode::Force(0o600),
            )?;
            files.push(p);
        }
        let state = Arc::new(ControlState {
            home: home.clone(),
            ..state
        });
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let subject = peer_subject(&stream, &state.home);
                    let (r, mut w) = stream.into_split();
                    let mut line = Vec::new();
                    let mut reader = BufReader::new(tokio::io::AsyncReadExt::take(
                        r,
                        MAX_REQUEST_BYTES as u64 + 1,
                    ));
                    let read =
                        tokio::time::timeout(DEFAULT_TIMEOUT, reader.read_until(b'\n', &mut line))
                            .await;
                    if !matches!(read, Ok(Ok(n)) if n > 0) || line.len() > MAX_REQUEST_BYTES {
                        return;
                    }
                    while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                        line.pop();
                    }
                    let resp = {
                        let state = state.clone();
                        tokio::task::spawn_blocking(move || {
                            state.handle_request_line(&line, subject.as_deref())
                        })
                        .await
                    };
                    if let Ok(resp) = resp {
                        let _ = tokio::time::timeout(DEFAULT_TIMEOUT, w.write_all(&resp)).await;
                    }
                });
            }
        });
        Ok(ControlServer { task, files })
    }

    /// Bind the per-home named pipe and serve.
    #[cfg(windows)]
    pub fn start(state: ControlState) -> io::Result<ControlServer> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::windows::named_pipe::ServerOptions;
        let name = windows_pipe_name(&state.home);
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)?;
        let state = Arc::new(state);
        let task = tokio::spawn(async move {
            loop {
                if server.connect().await.is_err() {
                    continue;
                }
                let conn = server;
                server = match ServerOptions::new()
                    .reject_remote_clients(true)
                    .create(&name)
                {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(conn);
                    let mut line = Vec::new();
                    let mut reader = BufReader::new(r);
                    let read =
                        tokio::time::timeout(DEFAULT_TIMEOUT, reader.read_until(b'\n', &mut line))
                            .await;
                    if !matches!(read, Ok(Ok(n)) if n > 0) || line.len() > MAX_REQUEST_BYTES {
                        return;
                    }
                    while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                        line.pop();
                    }
                    // ponytail: the pipe is same-user by its default DACL; no SID re-check.
                    let subject = std::env::var("USERNAME").ok().map(|u| format!("user:{u}"));
                    let resp = state.handle_request_line(&line, subject.as_deref());
                    let _ = w.write_all(&resp).await;
                });
            }
        });
        Ok(ControlServer {
            task,
            files: Vec::new(),
        })
    }
}

/// Client-side failure of a control query.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// No listener (nothing was sent): safe to start a gateway and retry.
    #[error("gateway control socket not reachable")]
    NotReached,
    /// Connected, but the exchange failed or answered `ok: false`.
    #[error("{0}")]
    Failed(String),
}

/// Send one raw request line and read one response line (blocking).
pub fn exchange(home: &Path, request: &[u8], timeout: Duration) -> Result<Vec<u8>, QueryError> {
    #[cfg(unix)]
    {
        use std::io::{Read, Write};
        let path = resolve_client_socket_path(home).ok_or(QueryError::NotReached)?;
        let mut s =
            std::os::unix::net::UnixStream::connect(&path).map_err(|_| QueryError::NotReached)?;
        let _ = s.set_read_timeout(Some(timeout));
        let _ = s.set_write_timeout(Some(timeout));
        s.write_all(request)
            .map_err(|e| QueryError::Failed(e.to_string()))?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 65536];
        loop {
            let n = s
                .read(&mut chunk)
                .map_err(|e| QueryError::Failed(e.to_string()))?;
            buf.extend_from_slice(&chunk[..n]);
            if n == 0 || buf.contains(&b'\n') {
                break;
            }
            if buf.len() > MAX_RESPONSE_BYTES {
                return Err(QueryError::Failed("response too large".into()));
            }
        }
        let line = buf
            .split(|b| *b == b'\n')
            .next()
            .unwrap_or_default()
            .to_vec();
        if line.is_empty() {
            return Err(QueryError::Failed("empty response".into()));
        }
        Ok(line)
    }
    #[cfg(windows)]
    {
        use std::io::{BufRead, BufReader, Write};
        let name = windows_pipe_name(home);
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
            .map_err(|_| QueryError::NotReached)?;
        let _ = timeout;
        f.write_all(request)
            .map_err(|e| QueryError::Failed(e.to_string()))?;
        let mut line = Vec::new();
        BufReader::new(f)
            .read_until(b'\n', &mut line)
            .map_err(|e| QueryError::Failed(e.to_string()))?;
        while line.last() == Some(&b'\n') {
            line.pop();
        }
        Ok(line)
    }
}

/// Ask `verb`; the `result` object on `ok: true`.
pub fn query(
    home: &Path,
    verb: &str,
    params: Option<Value>,
    timeout: Duration,
) -> Result<Map<String, Value>, QueryError> {
    let mut payload = json!({"verb": verb, "id": 1, "protocol": CONTROL_PROTOCOL_VERSION});
    if let Some(p) = params {
        payload["params"] = p;
    }
    let mut req = payload.to_string().into_bytes();
    req.push(b'\n');
    let raw = exchange(home, &req, timeout)?;
    let resp: Value =
        serde_json::from_slice(&raw).map_err(|e| QueryError::Failed(e.to_string()))?;
    if resp.get("ok") == Some(&json!(true)) {
        return resp
            .get("result")
            .and_then(Value::as_object)
            .cloned()
            .ok_or(QueryError::Failed("malformed result".into()));
    }
    Err(QueryError::Failed(
        resp.get("error")
            .and_then(Value::as_str)
            .unwrap_or("refused")
            .to_string(),
    ))
}

/// `identify` the gateway serving `home`.
pub fn identify(home: &Path) -> Result<Map<String, Value>, QueryError> {
    query(home, "identify", None, DEFAULT_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(home: &Path, tickets: Arc<TicketStore>) -> ControlState {
        ControlState {
            home: home.to_path_buf(),
            identify: Arc::new(|| {
                Map::from_iter([
                    ("protocol".into(), json!(1)),
                    ("kind".into(), json!("hermes-gateway")),
                ])
            }),
            status: Arc::new(Map::new),
            tickets: Some(tickets),
            verbs: HashMap::new(),
        }
    }

    fn line(st: &ControlState, req: Value, peer: Option<&str>) -> Value {
        serde_json::from_slice(&st.handle_request_line(req.to_string().as_bytes(), peer)).unwrap()
    }

    #[test]
    fn request_lines_follow_upstream_shapes() {
        let tmp = tempfile::tempdir().unwrap();
        let st = state(
            tmp.path(),
            Arc::new(TicketStore::new("i1", ["default".into()])),
        );
        let r = line(
            &st,
            json!({"verb": "identify", "id": 7, "protocol": 1}),
            None,
        );
        assert_eq!(r["ok"], true);
        assert_eq!(r["id"], 7);
        let r = line(&st, json!({"verb": "nope", "id": 1}), None);
        assert_eq!(r["error"], "unknown verb: 'nope'");
        assert_eq!(r["supported_verbs"], json!(["identify", "status"]));
        let r = line(&st, json!({"verb": "status"}), None);
        assert_eq!(r["result"]["protocol"], 1);
        let bad: Value = serde_json::from_slice(&st.handle_request_line(b"[1]", None)).unwrap();
        assert_eq!(bad["ok"], false);
    }

    #[test]
    fn session_ticket_requires_peer_and_exact_envelope() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(TicketStore::new("i1", ["default".into()]));
        let st = state(tmp.path(), store.clone());
        let req = json!({"protocol": 1, "verb": "session-ticket", "id": 1,
            "params": {"profile_id": "default", "instance_id": "i1", "purpose": "interactive"}});
        let r = line(&st, req.clone(), None);
        assert_eq!(
            r["error"],
            "PermissionError: authenticated runtime bootstrap unavailable"
        );
        let r = line(&st, req.clone(), Some("uid:501"));
        assert_eq!(r["result"]["expires_in_seconds"], 30);
        assert_eq!(r["result"]["runtime_protocol"], 1);
        let t = r["result"]["ticket"].as_str().unwrap();
        assert_eq!(
            store.redeem(t, None, "interactive").unwrap().subject,
            "uid:501"
        );
        let mut stale = req.clone();
        stale["params"]["instance_id"] = json!("old");
        assert_eq!(
            line(&st, stale, Some("uid:501"))["error"],
            "PermissionError: stale runtime instance"
        );
        let mut extra = req.clone();
        extra["params"]["evil"] = json!(1);
        assert_eq!(
            line(&st, extra, Some("uid:501"))["error"],
            "PermissionError: invalid bootstrap parameters"
        );
        let mut subj = req;
        subj["params"]["subject"] = json!("admin");
        assert_eq!(
            line(&st, subj, Some("uid:501"))["error"],
            "PermissionError: invalid bootstrap subject"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn socket_round_trip_and_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let server = ControlServer::start(state(
            &home,
            Arc::new(TicketStore::new("i1", ["default".into()])),
        ))
        .unwrap();
        let h = home.clone();
        let id = tokio::task::spawn_blocking(move || identify(&h))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id["kind"], "hermes-gateway");
        drop(server);
        assert!(!home.join(SOCKET_FILENAME).exists());
        let h = home.clone();
        assert!(matches!(
            tokio::task::spawn_blocking(move || identify(&h))
                .await
                .unwrap(),
            Err(QueryError::NotReached)
        ));
    }

    #[test]
    fn long_homes_use_pointer_fallback() {
        let long = PathBuf::from(format!("/tmp/{}", "x".repeat(120)));
        let (bind, pointer) = resolve_server_socket_path(&long);
        assert!(pointer.is_some());
        assert!(bind.to_string_lossy().len() <= MAX_UNIX_PATH);
        assert!(bind.to_string_lossy().contains("hermes-gw-"));
        assert!(windows_pipe_name(&long).starts_with(r"\\.\pipe\hermes-gateway-"));
    }
}
