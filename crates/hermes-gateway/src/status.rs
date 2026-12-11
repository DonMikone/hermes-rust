//! Gateway process files, byte-compatible with upstream `gateway/status.py`,
//! `gateway/runtime_ownership.py` and `gateway/status_scoped_locks.py`:
//! `gateway.pid` (JSON PID record, O_EXCL), `gateway.lock` (flock + record), `gateway_state.json`,
//! machine-local token locks and the `--replace` / stop markers.

use crate::pyjson;
use serde_json::{Map, Value, json};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `_GATEWAY_KIND`.
pub const GATEWAY_KIND: &str = "hermes-gateway";
/// `gateway.pid`.
pub const PID_FILENAME: &str = "gateway.pid";
/// `gateway.lock`.
pub const LOCK_FILENAME: &str = "gateway.lock";
/// `gateway_state.json`.
pub const RUNTIME_STATUS_FILE: &str = "gateway_state.json";
/// Scoped token-lock directory name.
pub const LOCKS_DIRNAME: &str = "gateway-locks";
/// `.gateway-takeover.json`.
pub const TAKEOVER_MARKER_FILENAME: &str = ".gateway-takeover.json";
/// `.gateway-planned-stop.json`.
pub const PLANNED_STOP_MARKER_FILENAME: &str = ".gateway-planned-stop.json";
/// Marker TTL (s).
pub const MARKER_TTL_S: i64 = 60;
/// `gateway_state.json` freshness window (s).
pub const RUNTIME_STATUS_STALE_TTL_S: i64 = 120;

/// Upstream `datetime.now(UTC).isoformat()`.
pub fn utc_now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
        .to_string()
}

/// Resolved home path (`_canonical_hermes_home`).
pub fn canonical_home(home: &Path) -> PathBuf {
    std::fs::canonicalize(home).unwrap_or_else(|_| hermes_core::home::resolve_lenient(home))
}

/// `<home>/gateway.pid`.
pub fn pid_path(home: &Path) -> PathBuf {
    home.join(PID_FILENAME)
}

/// `<home>/gateway.lock`.
pub fn lock_path(home: &Path) -> PathBuf {
    home.join(LOCK_FILENAME)
}

/// `<home>/gateway_state.json`.
pub fn runtime_status_path(home: &Path) -> PathBuf {
    home.join(RUNTIME_STATUS_FILE)
}

/// Linux PID-namespace inode (`process_identity.pid_namespace_id`); `None` elsewhere.
pub fn pid_namespace_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let link = std::fs::read_link("/proc/self/ns/pid").ok()?;
        let s = link.to_string_lossy().into_owned();
        let start = s.find('[')? + 1;
        let end = s[start..].find(']')? + start;
        Some(s[start..end].to_string())
    }
    #[cfg(not(target_os = "linux"))]
    None
}

/// Per-process start-time fingerprint (`_get_process_start_time`): Linux `/proc/<pid>/stat`
/// field 22 (ticks since boot); macOS kernel start in centiseconds since the epoch (psutil's
/// `create_time() * 100`).
pub fn process_start_time(pid: i64) -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let close = raw.iter().rposition(|&b| b == b')')?;
        let rest = String::from_utf8_lossy(&raw[close + 1..]).into_owned();
        rest.split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(target_os = "macos")]
    {
        let pid = i32::try_from(pid).ok()?;
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: `info` is a properly sized, writable proc_bsdinfo buffer.
        let n = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        if n != size {
            return None;
        }
        let secs = info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6;
        Some((secs * 100.0).round() as i64)
    }
    // ponytail: no start-time fingerprint on Windows/other Unix; PID equality decides there.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Is `pid` alive (zombies count as dead)?
pub fn pid_exists(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(p) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 only probes existence/permission.
        let rc = unsafe { libc::kill(p, 0) };
        let alive = rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            return false;
        }
        !process_is_zombie(pid)
    }
    #[cfg(windows)]
    {
        // ponytail: Windows liveness via `tasklist` filter; upgrade to OpenProcess FFI if hot.
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
            .unwrap_or(false)
    }
}

fn process_is_zombie(pid: i64) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit_once(')')
                    .map(|(_, r)| r.split_whitespace().next() == Some("Z"))
            })
            .unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(p) = i32::try_from(pid) else {
            return false;
        };
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        // SAFETY: sized writable buffer.
        let n = unsafe {
            libc::proc_pidinfo(p, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        n == size && info.pbi_status == libc::SZOMB
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        false
    }
}

/// `T`/`t` state (Linux only).
fn process_is_stopped(pid: i64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("State:"))
                .and_then(|l| l.split_whitespace().nth(1).map(|st| st == "T" || st == "t"))
        })
        .unwrap_or(false)
}

/// Process command line as one string (`/proc`, else `ps`).
pub fn read_process_cmdline(pid: i64) -> Option<String> {
    if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline"))
        && !raw.is_empty()
    {
        let s: Vec<u8> = raw
            .into_iter()
            .map(|b| if b == 0 { b' ' } else { b })
            .collect();
        return Some(String::from_utf8_lossy(&s).trim().to_string());
    }
    #[cfg(unix)]
    {
        let out = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !s.is_empty()).then_some(s)
    }
    #[cfg(not(unix))]
    None
}

/// `argv` recorded for this process.
pub fn record_argv() -> Vec<String> {
    std::env::args().collect()
}

/// `_build_pid_record` for `home`.
pub fn build_pid_record(home: &Path) -> Map<String, Value> {
    let pid = std::process::id() as i64;
    let mut m = Map::new();
    m.insert("pid".into(), json!(pid));
    m.insert("kind".into(), json!(GATEWAY_KIND));
    m.insert("argv".into(), json!(record_argv()));
    m.insert("start_time".into(), json!(process_start_time(pid)));
    m.insert(
        "hermes_home".into(),
        json!(canonical_home(home).to_string_lossy()),
    );
    m.insert("pidns".into(), json!(pid_namespace_id()));
    m
}

/// JSON object at `path` (`bare_pid_ok`: a legacy bare integer becomes `{"pid": N}`).
pub fn read_json_file(path: &Path, bare_pid_ok: bool) -> Option<Map<String, Value>> {
    let raw = hermes_core::fsutil::read_utf8_sig(path).ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(m)) => Some(m),
        Ok(Value::Number(n)) if bare_pid_ok => n
            .as_i64()
            .map(|p| Map::from_iter([("pid".to_string(), json!(p))])),
        Ok(_) => None,
        Err(_) if bare_pid_ok => raw
            .parse::<i64>()
            .ok()
            .map(|p| Map::from_iter([("pid".to_string(), json!(p))])),
        Err(_) => None,
    }
}

/// Atomic compact JSON write (`atomic_json_write(indent=None, separators=(",", ":"))`).
pub fn write_json_file(path: &Path, payload: &Map<String, Value>) -> io::Result<()> {
    let body = pyjson::dumps_compact(&Value::Object(payload.clone()));
    hermes_core::fsutil::atomic_write(path, body.as_bytes(), hermes_core::fsutil::Mode::Preserve)
}

/// `O_CREAT|O_EXCL` + `json.dump` (unlinks on a failed write).
pub fn write_json_excl(path: &Path, record: &Map<String, Value>) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).open(path)?;
    let body = pyjson::dumps(&Value::Object(record.clone()));
    if let Err(e) = f.write_all(body.as_bytes()) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

/// `_pid_from_record`.
pub fn pid_from_record(record: &Map<String, Value>, key: &str) -> Option<i64> {
    match record.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn start_times_conflict(recorded: Option<&Value>, current: Option<i64>) -> bool {
    match (recorded.and_then(Value::as_i64), current) {
        (Some(r), Some(c)) => r != c,
        _ => false,
    }
}

/// A record names a process in this PID namespace (unstamped records are probed).
pub fn record_pidns_is_ours(record: &Map<String, Value>) -> bool {
    match record.get("pidns").and_then(Value::as_str) {
        None => true,
        Some(ns) => pid_namespace_id().is_some_and(|ours| ours == ns),
    }
}

/// Record's PID when alive and its start time agrees (`_live_pid_from_record`).
pub fn live_pid_from_record(record: &Map<String, Value>) -> Option<i64> {
    let pid = pid_from_record(record, "pid")?;
    if !pid_exists(pid) || start_times_conflict(record.get("start_time"), process_start_time(pid)) {
        return None;
    }
    Some(pid)
}

/// Upstream `_gateway_command_subcommand` == `run`, extended with the `hermes-rs` launcher.
pub fn looks_like_gateway_command_line(command: &str) -> bool {
    gateway_command_subcommand(command).as_deref() == Some("run")
}

fn gateway_command_subcommand(command: &str) -> Option<String> {
    let tokens: Vec<String> = command
        .split_whitespace()
        .map(|t| {
            t.trim_matches(['"', '\''])
                .replace('\\', "/")
                .to_lowercase()
        })
        .collect();
    let basenames: Vec<&str> = tokens
        .iter()
        .map(|t| t.rsplit('/').next().unwrap_or(t))
        .collect();
    if tokens.is_empty() || basenames[0] == "osascript" {
        return None;
    }
    if tokens
        .iter()
        .any(|t| t == "gateway/run.py" || t.ends_with("/gateway/run.py"))
        || tokens
            .windows(2)
            .any(|w| w[0] == "-m" && w[1] == "gateway.run")
        || basenames.iter().any(|b| {
            matches!(
                *b,
                "desktop-gateway.py" | "hermes-gateway" | "hermes-gateway.exe"
            )
        })
    {
        return Some("run".into());
    }
    let joined = tokens.join(" ");
    let launchers = [
        "hermes",
        "hermes.exe",
        "hermes-rs",
        "hermes-rs.exe",
        "hermes-agent",
    ];
    if !joined.contains("hermes_cli.main")
        && !joined.contains("hermes_cli/main.py")
        && !basenames.iter().any(|b| launchers.contains(b))
    {
        return None;
    }
    let filtered: Vec<&String> = tokens
        .iter()
        .enumerate()
        .filter(|(i, t)| {
            !matches!(t.as_str(), "--profile" | "-p")
                && !t.starts_with("--profile=")
                && !t.starts_with("-p=")
                && !(*i > 0 && matches!(tokens[i - 1].as_str(), "--profile" | "-p"))
        })
        .map(|(_, t)| t)
        .collect();
    let pos = filtered.iter().position(|t| t.as_str() == "gateway")?;
    let rest = &filtered[pos + 1..];
    if rest
        .iter()
        .any(|t| t.as_str() == "-h" || t.as_str() == "--help")
    {
        return None;
    }
    Some(
        rest.iter()
            .find(|t| !t.starts_with('-'))
            .map_or("run".to_string(), |t| t.to_string()),
    )
}

// ── gateway.lock (runtime ownership) ─────────────────────────────────────────────

/// Held `gateway.lock` flock; released on drop.
#[derive(Debug)]
pub struct RuntimeLock {
    file: File,
    home: PathBuf,
}

impl RuntimeLock {
    /// The canonical home this lock owns.
    pub fn home(&self) -> &Path {
        &self.home
    }
}

impl Drop for RuntimeLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Reserve `home` (`ProfileOwnership.reserve`): flock `gateway.lock` non-blocking, then write the
/// PID record into it. `Ok(None)` = another process owns the profile.
pub fn acquire_runtime_lock(home: &Path) -> io::Result<Option<RuntimeLock>> {
    let home = canonical_home(home);
    std::fs::create_dir_all(&home)?;
    let path = lock_path(&home);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let same = std::fs::symlink_metadata(&path)
            .and_then(|a| {
                file.metadata()
                    .map(|b| a.ino() == b.ino() && a.dev() == b.dev())
            })
            .unwrap_or(false);
        if !same {
            let _ = file.unlock();
            return Ok(None);
        }
    }
    let mut record = build_pid_record(&home);
    record.insert("hermes_home".into(), json!(home.to_string_lossy()));
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(pyjson::dumps(&Value::Object(record)).as_bytes())?;
    file.flush()?;
    let _ = file.sync_all();
    Ok(Some(RuntimeLock { file, home }))
}

/// Another process holds `gateway.lock`'s flock right now.
pub fn is_runtime_lock_active(home: &Path) -> bool {
    let path = lock_path(home);
    let Ok(file) = OpenOptions::new().read(true).append(true).open(&path) else {
        return path.exists();
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

/// Read `gateway.pid`.
pub fn read_pid_record(home: &Path) -> Option<Map<String, Value>> {
    read_json_file(&pid_path(home), true)
}

/// Read `gateway.lock`'s record.
pub fn read_lock_record(home: &Path) -> Option<Map<String, Value>> {
    let mut s = String::new();
    File::open(lock_path(home))
        .ok()?
        .read_to_string(&mut s)
        .ok()?;
    match serde_json::from_str(s.trim()) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

/// Write `gateway.pid` with O_EXCL (a racing owner's `AlreadyExists` propagates).
pub fn write_pid_file(home: &Path) -> io::Result<()> {
    std::fs::create_dir_all(home)?;
    write_json_excl(&pid_path(home), &build_pid_record(home))
}

/// Remove `gateway.pid` when it names this process.
pub fn remove_pid_file(home: &Path) {
    if read_pid_record(home).and_then(|r| pid_from_record(&r, "pid"))
        == Some(std::process::id() as i64)
    {
        let _ = std::fs::remove_file(pid_path(home));
    }
}

/// PID of the live gateway serving `home` (lock held + PID record alive), cleaning a stale
/// `gateway.pid` when nothing holds the lock (`get_running_pid`).
pub fn get_running_pid(home: &Path) -> Option<i64> {
    if is_runtime_lock_active(home) {
        for record in [read_pid_record(home), read_lock_record(home)]
            .into_iter()
            .flatten()
        {
            if !record_pidns_is_ours(&record) {
                continue;
            }
            if let Some(pid) = live_pid_from_record(&record) {
                return Some(pid);
            }
        }
        return read_runtime_status(home)
            .filter(|r| !runtime_status_is_stale(r))
            .and_then(|r| live_pid_from_record(&r));
    }
    let _ = std::fs::remove_file(pid_path(home));
    None
}

/// SIGTERM (or SIGKILL with `force`); a provided start time that no longer matches refuses.
pub fn terminate_pid(pid: i64, force: bool, expected_start_time: Option<i64>) -> io::Result<()> {
    if let Some(expected) = expected_start_time
        && let Some(current) = process_start_time(pid)
        && current != expected
    {
        return Err(io::Error::other(format!(
            "refusing to kill PID {pid}; process identity changed"
        )));
    }
    #[cfg(unix)]
    {
        let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: plain kill(2).
        if unsafe { libc::kill(pid as i32, sig) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T"]);
        if force {
            cmd.arg("/F");
        }
        let st = cmd.status()?;
        if st.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("taskkill failed for PID {pid}")))
        }
    }
}

// ── gateway_state.json ─────────────────────────────────────────────────────────

/// Read `gateway_state.json`.
pub fn read_runtime_status(home: &Path) -> Option<Map<String, Value>> {
    read_json_file(&runtime_status_path(home), false)
}

fn iso_age_s(raw: &str) -> Option<i64> {
    let t = chrono::DateTime::parse_from_rfc3339(raw.trim()).ok()?;
    Some((chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds())
}

/// `updated_at` older than the TTL, missing or unparseable.
pub fn runtime_status_is_stale(record: &Map<String, Value>) -> bool {
    record
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(iso_age_s)
        .is_none_or(|age| age > RUNTIME_STATUS_STALE_TTL_S)
}

/// One platform's status update.
#[derive(Debug, Default, Clone)]
pub struct PlatformStatus {
    pub state: Option<String>,
    pub error_code: Option<Option<String>>,
    pub error_message: Option<Option<String>>,
}

/// Process-wide `gateway_state.json` writer (`write_runtime_status`).
#[derive(Debug)]
pub struct RuntimeStatus {
    home: PathBuf,
    state: Mutex<Map<String, Value>>,
}

impl RuntimeStatus {
    /// Start a fresh `starting` record for `home`.
    pub fn new(home: &Path) -> Self {
        let mut m = build_pid_record(home);
        for (k, v) in [
            ("gateway_state", json!("starting")),
            ("exit_reason", Value::Null),
            ("restart_requested", json!(false)),
            ("active_agents", json!(0)),
            ("platforms", json!({})),
            ("session_store", json!({"status": "unknown"})),
            ("updated_at", json!(utc_now_iso())),
            ("code_sha", Value::Null),
            ("code_version", json!(env!("CARGO_PKG_VERSION"))),
        ] {
            m.insert(k.into(), v);
        }
        RuntimeStatus {
            home: home.to_path_buf(),
            state: Mutex::new(m),
        }
    }

    /// Merge `fields` (top-level keys) and an optional platform update, then persist.
    pub fn update(
        &self,
        fields: &[(&str, Value)],
        platform: Option<(&str, PlatformStatus)>,
    ) -> io::Result<()> {
        let snapshot = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for (k, v) in fields {
                st.insert((*k).to_string(), v.clone());
            }
            st.insert("updated_at".into(), json!(utc_now_iso()));
            if let Some((name, p)) = platform {
                let pid = std::process::id() as i64;
                let platforms = st.entry("platforms").or_insert_with(|| json!({}));
                if !platforms.is_object() {
                    *platforms = json!({});
                }
                let entry = platforms
                    .as_object_mut()
                    .map(|m| m.entry(name).or_insert_with(|| json!({})))
                    .expect("platforms object");
                if !entry.is_object() {
                    *entry = json!({});
                }
                let e = entry.as_object_mut().expect("object");
                if let Some(s) = &p.state {
                    e.insert("state".into(), json!(s));
                    if s == "connected" {
                        e.insert("needs_attention".into(), json!(false));
                        e.insert("retrying_since".into(), Value::Null);
                    }
                }
                if let Some(c) = p.error_code {
                    e.insert("error_code".into(), json!(c));
                }
                if let Some(m) = p.error_message {
                    e.insert("error_message".into(), json!(m));
                }
                e.insert("updated_at".into(), json!(utc_now_iso()));
                e.insert("writer_pid".into(), json!(pid));
                e.insert("writer_start_time".into(), json!(process_start_time(pid)));
            }
            st.clone()
        };
        write_json_file(&runtime_status_path(&self.home), &snapshot)
    }

    /// Current snapshot.
    pub fn snapshot(&self) -> Map<String, Value> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

// ── scoped token locks ──────────────────────────────────────────────────────────

/// `$HERMES_GATEWAY_LOCK_DIR`, else `$XDG_STATE_HOME/hermes/gateway-locks` (absolute only), else
/// `~/.local/state/hermes/gateway-locks`.
pub fn lock_dir() -> PathBuf {
    if let Some(o) = std::env::var_os("HERMES_GATEWAY_LOCK_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(o);
    }
    let xdg = std::env::var("XDG_STATE_HOME").unwrap_or_default();
    let base = if Path::new(&xdg).is_absolute() {
        PathBuf::from(xdg)
    } else {
        crate::media::expanduser("~").join(".local").join("state")
    };
    base.join("hermes").join(LOCKS_DIRNAME)
}

fn scope_hash(identity: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(identity.as_bytes());
    d.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// `<lock_dir>/<scope>-<sha256(identity)[:16]>.lock`.
pub fn scope_lock_path(scope: &str, identity: &str) -> PathBuf {
    lock_dir().join(format!("{scope}-{}.lock", scope_hash(identity)))
}

fn scoped_lock_is_stale(existing: &Map<String, Value>, pid: Option<i64>) -> bool {
    let Some(pid) = pid else { return true };
    if !record_pidns_is_ours(existing) {
        // Foreign PID namespace: judged by its home's runtime flock.
        return existing
            .get("hermes_home")
            .and_then(Value::as_str)
            .is_none_or(|h| !is_runtime_lock_active(Path::new(h)));
    }
    if !pid_exists(pid) || start_times_conflict(existing.get("start_time"), process_start_time(pid))
    {
        return true;
    }
    let process_owner = existing
        .get("metadata")
        .and_then(|m| m.get("owner_kind"))
        .and_then(Value::as_str)
        == Some("process");
    if !process_owner
        && let Some(cmd) = read_process_cmdline(pid)
        && !looks_like_gateway_command_line(&cmd)
    {
        return true;
    }
    process_is_stopped(pid)
}

/// Acquire a machine-local lock keyed by scope + identity (one bot token across homes):
/// `(acquired, existing_record)`. The record carries `metadata.owner_kind = "process"` so a
/// Python gateway validates a Rust holder by PID/start time instead of its argv (whose
/// `hermes-rs` launcher Python's command-line matcher does not know).
pub fn acquire_scoped_lock(
    scope: &str,
    identity: &str,
    metadata: Option<Value>,
) -> io::Result<(bool, Option<Value>)> {
    acquire_scoped_lock_at(&scope_lock_path(scope, identity), scope, identity, metadata)
}

fn acquire_scoped_lock_at(
    path: &Path,
    scope: &str,
    identity: &str,
    metadata: Option<Value>,
) -> io::Result<(bool, Option<Value>)> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let home = hermes_core::home::Resolver::process().hermes_home();
    let mut record = build_pid_record(&home);
    record.insert("scope".into(), json!(scope));
    record.insert("identity_hash".into(), json!(scope_hash(identity)));
    let mut meta = match metadata {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    meta.entry("owner_kind").or_insert_with(|| json!("process"));
    record.insert("metadata".into(), Value::Object(meta));
    record.insert("updated_at".into(), json!(utc_now_iso()));
    if let Some(p) = profile_label_for_home(&home) {
        record.insert("profile".into(), json!(p));
    }
    let existing = read_json_file(path, false);
    if existing.is_none() && path.exists() {
        let _ = std::fs::remove_file(path);
    }
    if let Some(existing) = existing {
        let epid = pid_from_record(&existing, "pid");
        if epid == Some(std::process::id() as i64) && record_pidns_is_ours(&existing) {
            write_json_file(path, &record)?;
            return Ok((true, Some(Value::Object(existing))));
        }
        if !scoped_lock_is_stale(&existing, epid) {
            return Ok((false, Some(Value::Object(existing))));
        }
        let tomb = path.with_file_name(format!(
            "{}.stale",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        if std::fs::rename(path, &tomb).is_ok() {
            let _ = std::fs::remove_file(&tomb);
        }
    }
    match write_json_excl(path, &record) {
        Ok(()) => Ok((true, None)),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            Ok((false, read_json_file(path, false).map(Value::Object)))
        }
        Err(e) => Err(e),
    }
}

/// Release a scope lock this PID owns.
pub fn release_scoped_lock(scope: &str, identity: &str) {
    let path = scope_lock_path(scope, identity);
    if let Some(rec) = read_json_file(&path, false)
        && pid_from_record(&rec, "pid") == Some(std::process::id() as i64)
        && record_pidns_is_ours(&rec)
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Remove scoped locks owned by `owner_pid` (all when `None`); returns the count removed.
pub fn release_all_scoped_locks(owner_pid: Option<i64>) -> usize {
    let Ok(rd) = std::fs::read_dir(lock_dir()) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "lock") {
            continue;
        }
        if let Some(pid) = owner_pid
            && read_json_file(&p, false).and_then(|r| pid_from_record(&r, "pid")) != Some(pid)
        {
            continue;
        }
        if std::fs::remove_file(&p).is_ok() {
            n += 1;
        }
    }
    n
}

/// Profile label for a home: `profiles/<name>` → name, the root → `default`.
pub fn profile_label_for_home(home: &Path) -> Option<String> {
    let home = canonical_home(home);
    let parent = home.parent()?;
    if parent.file_name().is_some_and(|n| n == "profiles") {
        return home.file_name().map(|n| n.to_string_lossy().into_owned());
    }
    Some("default".into())
}

// ── --replace / stop markers ─────────────────────────────────────────────────────

/// Record that `target_pid` (serving `target_home`) is being replaced by this process.
pub fn write_takeover_marker(target_home: &Path, target_pid: i64, own_home: &Path) -> bool {
    let marker_home = canonical_home(target_home);
    let rec = Map::from_iter([
        ("target_pid".to_string(), json!(target_pid)),
        (
            "target_start_time".to_string(),
            json!(process_start_time(target_pid)),
        ),
        (
            "target_hermes_home".to_string(),
            json!(marker_home.to_string_lossy()),
        ),
        ("replacer_pid".to_string(), json!(std::process::id())),
        (
            "replacer_hermes_home".to_string(),
            json!(canonical_home(own_home).to_string_lossy()),
        ),
        ("written_at".to_string(), json!(utc_now_iso())),
    ]);
    write_json_file(&marker_home.join(TAKEOVER_MARKER_FILENAME), &rec).is_ok()
}

/// Record a planned `gateway stop` of `target_pid` (the target exits 0 instead of 1).
pub fn write_planned_stop_marker(home: &Path, target_pid: i64) -> bool {
    let rec = Map::from_iter([
        ("target_pid".to_string(), json!(target_pid)),
        (
            "target_start_time".to_string(),
            json!(process_start_time(target_pid)),
        ),
        ("written_at".to_string(), json!(utc_now_iso())),
    ]);
    write_json_file(&home.join(PLANNED_STOP_MARKER_FILENAME), &rec).is_ok()
}

fn consume_marker_for_self(path: &Path, home: &Path) -> bool {
    let Some(rec) = read_json_file(path, false) else {
        return false;
    };
    let _ = std::fs::remove_file(path);
    let Some(target) = pid_from_record(&rec, "target_pid") else {
        return false;
    };
    if rec
        .get("written_at")
        .and_then(Value::as_str)
        .and_then(iso_age_s)
        .is_none_or(|a| a > MARKER_TTL_S)
    {
        return false;
    }
    if let Some(th) = rec.get("target_hermes_home").and_then(Value::as_str)
        && canonical_home(Path::new(th)) != canonical_home(home)
    {
        return false;
    }
    let me = std::process::id() as i64;
    if target != me {
        return false;
    }
    match (
        rec.get("target_start_time").and_then(Value::as_i64),
        process_start_time(me),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Consume the takeover marker: `true` = planned takeover (exit 0).
pub fn consume_takeover_marker_for_self(home: &Path) -> bool {
    consume_marker_for_self(&canonical_home(home).join(TAKEOVER_MARKER_FILENAME), home)
}

/// Consume the planned-stop marker: `true` = planned stop (exit 0).
pub fn consume_planned_stop_marker_for_self(home: &Path) -> bool {
    consume_marker_for_self(&home.join(PLANNED_STOP_MARKER_FILENAME), home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_record_fields_and_order() {
        let tmp = tempfile::tempdir().unwrap();
        let r = build_pid_record(tmp.path());
        let keys: Vec<_> = r.keys().cloned().collect();
        assert_eq!(
            keys,
            ["pid", "kind", "argv", "start_time", "hermes_home", "pidns"]
        );
        assert_eq!(r["kind"], "hermes-gateway");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(r["start_time"].is_i64());
    }

    #[test]
    fn pid_file_is_exclusive_and_legacy_bare_pid_reads() {
        let tmp = tempfile::tempdir().unwrap();
        write_pid_file(tmp.path()).unwrap();
        assert_eq!(
            write_pid_file(tmp.path()).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let raw = std::fs::read_to_string(pid_path(tmp.path())).unwrap();
        assert!(
            raw.starts_with(r#"{"pid": "#),
            "python json.dump layout: {raw}"
        );
        std::fs::write(pid_path(tmp.path()), "4242\n").unwrap();
        assert_eq!(
            pid_from_record(&read_pid_record(tmp.path()).unwrap(), "pid"),
            Some(4242)
        );
    }

    #[test]
    fn runtime_lock_is_exclusive_within_and_across_handles() {
        let tmp = tempfile::tempdir().unwrap();
        let held = acquire_runtime_lock(tmp.path())
            .unwrap()
            .expect("first owner");
        assert!(acquire_runtime_lock(tmp.path()).unwrap().is_none());
        assert!(is_runtime_lock_active(tmp.path()));
        let rec = read_lock_record(tmp.path()).unwrap();
        assert_eq!(
            pid_from_record(&rec, "pid"),
            Some(std::process::id() as i64)
        );
        drop(held);
        assert!(!is_runtime_lock_active(tmp.path()));
        assert!(acquire_runtime_lock(tmp.path()).unwrap().is_some());
    }

    #[test]
    fn scoped_lock_conflict_stale_recovery_and_self_reacquire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telegram-bot-token-x.lock");
        let (ok, prev) = acquire_scoped_lock_at(&path, "telegram-bot-token", "tok", None).unwrap();
        assert!(ok && prev.is_none());
        let rec = read_json_file(&path, false).unwrap();
        assert_eq!(rec["metadata"]["owner_kind"], "process");
        assert_eq!(rec["identity_hash"].as_str().unwrap().len(), 16);
        // Same PID re-acquires.
        assert!(
            acquire_scoped_lock_at(&path, "telegram-bot-token", "tok", None)
                .unwrap()
                .0
        );
        // A dead holder is stale and taken over.
        let mut dead = rec.clone();
        dead.insert("pid".into(), json!(999_999_999));
        write_json_file(&path, &dead).unwrap();
        assert!(
            acquire_scoped_lock_at(&path, "telegram-bot-token", "tok", None)
                .unwrap()
                .0
        );
        // A live foreign process-owned holder blocks.
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let mut live = rec.clone();
        live.insert("pid".into(), json!(child.id()));
        live.insert(
            "start_time".into(),
            json!(process_start_time(child.id() as i64)),
        );
        write_json_file(&path, &live).unwrap();
        let (ok, existing) =
            acquire_scoped_lock_at(&path, "telegram-bot-token", "tok", None).unwrap();
        assert!(!ok);
        assert_eq!(existing.unwrap()["pid"], json!(child.id()));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn gateway_command_lines() {
        assert!(looks_like_gateway_command_line(
            "/usr/bin/python3 -m hermes_cli.main gateway run"
        ));
        assert!(looks_like_gateway_command_line(
            "/home/u/.local/bin/hermes -p work gateway run --replace"
        ));
        assert!(looks_like_gateway_command_line("/opt/hermes-rs gateway"));
        assert!(!looks_like_gateway_command_line("hermes gateway status"));
        assert!(!looks_like_gateway_command_line("python -m tui_gateway"));
        assert!(!looks_like_gateway_command_line(
            "hermes gateway run --help"
        ));
    }

    #[test]
    fn markers_match_only_this_process_and_expire() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(write_planned_stop_marker(
            tmp.path(),
            std::process::id() as i64
        ));
        assert!(consume_planned_stop_marker_for_self(tmp.path()));
        assert!(!tmp.path().join(PLANNED_STOP_MARKER_FILENAME).exists());
        assert!(write_planned_stop_marker(tmp.path(), 1));
        assert!(!consume_planned_stop_marker_for_self(tmp.path()));
    }

    #[test]
    fn runtime_status_merges_platform_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let st = RuntimeStatus::new(tmp.path());
        st.update(
            &[("gateway_state", json!("running"))],
            Some((
                "telegram",
                PlatformStatus {
                    state: Some("connected".into()),
                    ..Default::default()
                },
            )),
        )
        .unwrap();
        let rec = read_runtime_status(tmp.path()).unwrap();
        assert_eq!(rec["gateway_state"], "running");
        assert_eq!(rec["platforms"]["telegram"]["state"], "connected");
        assert_eq!(rec["platforms"]["telegram"]["needs_attention"], false);
        assert!(!runtime_status_is_stale(&rec));
    }
}
