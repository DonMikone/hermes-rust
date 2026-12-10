//! The profile's cron store: `<home>/cron/jobs.json` with its `.jobs.lock` / `.fire-*.lock`
//! fences, per-run output files, liveness markers and the config/env knobs cron honours
//! (`cron/jobs.py` storage half).

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono_tz::Tz;
use hermes_core::config::Config;
use hermes_core::fsutil::{self, Mode};
use serde_json::{Map, Value};

use crate::clock::{Clock, Zone, isoformat, output_stamp};
use crate::{CronError, Result};

/// One job record exactly as stored: key order and unknown keys survive every rewrite.
pub type Job = Map<String, Value>;

/// Upper bound on waiting for the cross-process `.jobs.lock` / fire fence.
pub const JOBS_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const SAVE_JOBS_MERGE_ATTEMPTS: usize = 5;
pub const COMPLETED_ONESHOT_RETENTION_DAYS: f64 = 7.0;
pub const CRON_OUTPUT_DEFAULT_KEEP: i64 = 50;
pub const DEFAULT_CRON_INACTIVITY_TIMEOUT: f64 = 600.0;
pub const DEFAULT_SCRIPT_TIMEOUT: f64 = 3600.0;

/// Config / env knobs cron reads (`cron.*` in config.yaml, `HERMES_CRON_*` env).
#[derive(Clone, Debug)]
pub struct CronSettings {
    /// `cron.completed_retention_days`; non-positive keeps completed one-shots forever.
    pub completed_retention_days: f64,
    /// `cron.output_retention`; non-positive disables output pruning.
    pub output_retention: i64,
    /// `cron.catch_up_missed` (only a literal `false` disables).
    pub catch_up_missed: bool,
    /// `cron.retry_unreachable` (only a literal `false` disables).
    pub retry_unreachable: bool,
    /// `HERMES_CRON_MAX_PARALLEL` > `cron.max_parallel_jobs` > unbounded (`None`).
    pub max_parallel_jobs: Option<usize>,
    /// `HERMES_CRON_TIMEOUT` (inactivity seconds, 0 = unlimited; default 600).
    pub inactivity_timeout: f64,
    /// `HERMES_CRON_SCRIPT_TIMEOUT` > `cron.script_timeout_seconds` > 3600.
    pub script_timeout: f64,
    /// `cron.failure_nudge_threshold` (default 3, 0 disables).
    pub failure_nudge_threshold: i64,
    /// `cron.mirror_delivery`.
    pub mirror_delivery: bool,
    /// `cron.wrap_response` (default true).
    pub wrap_response: bool,
}

impl Default for CronSettings {
    fn default() -> Self {
        CronSettings {
            completed_retention_days: COMPLETED_ONESHOT_RETENTION_DAYS,
            output_retention: CRON_OUTPUT_DEFAULT_KEEP,
            catch_up_missed: true,
            retry_unreachable: true,
            max_parallel_jobs: None,
            inactivity_timeout: DEFAULT_CRON_INACTIVITY_TIMEOUT,
            script_timeout: DEFAULT_SCRIPT_TIMEOUT,
            failure_nudge_threshold: 3,
            mirror_delivery: false,
            wrap_response: true,
        }
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

impl CronSettings {
    /// Build from the effective `cron:` config section and an env lookup.
    pub fn from_parts(cron: Option<&Value>, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let d = CronSettings::default();
        let get = |k: &str| cron.and_then(|c| c.get(k));
        let env_num = |k: &str| {
            env(k)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let max_parallel = match env_num("HERMES_CRON_MAX_PARALLEL") {
            Some(raw) => match raw.parse::<i64>() {
                Ok(n) => usize::try_from(n).ok().filter(|n| *n > 0),
                Err(_) => {
                    tracing::warn!(
                        "Invalid HERMES_CRON_MAX_PARALLEL value; defaulting to unbounded"
                    );
                    cfg_parallel(get("max_parallel_jobs"))
                }
            },
            None => cfg_parallel(get("max_parallel_jobs")),
        };
        let inactivity = match env_num("HERMES_CRON_TIMEOUT") {
            None => DEFAULT_CRON_INACTIVITY_TIMEOUT,
            Some(raw) => raw.parse().unwrap_or_else(|_| {
                tracing::warn!("Invalid HERMES_CRON_TIMEOUT={raw:?}; using default 600s");
                DEFAULT_CRON_INACTIVITY_TIMEOUT
            }),
        };
        let script_timeout = env_num("HERMES_CRON_SCRIPT_TIMEOUT")
            .and_then(|r| r.parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .or_else(|| num(get("script_timeout_seconds")).filter(|v| *v > 0.0))
            .unwrap_or(DEFAULT_SCRIPT_TIMEOUT);
        CronSettings {
            completed_retention_days: num(get("completed_retention_days"))
                .unwrap_or(d.completed_retention_days),
            output_retention: num(get("output_retention")).map_or(d.output_retention, |v| v as i64),
            catch_up_missed: get("catch_up_missed") != Some(&Value::Bool(false)),
            retry_unreachable: get("retry_unreachable") != Some(&Value::Bool(false)),
            max_parallel_jobs: max_parallel,
            inactivity_timeout: inactivity,
            script_timeout,
            failure_nudge_threshold: num(get("failure_nudge_threshold"))
                .map_or(d.failure_nudge_threshold, |v| v as i64),
            mirror_delivery: get("mirror_delivery")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            wrap_response: get("wrap_response").is_none_or(|v| crate::jobs::truthy(Some(v))),
        }
    }

    /// From `<home>/config.yaml` and the process environment; a broken config keeps defaults.
    pub fn load(home: &Path) -> Self {
        let cfg = Config::load(home).ok();
        let cron = cfg.as_ref().and_then(|c| c.get("cron"));
        Self::from_parts(cron, &|k| std::env::var(k).ok())
    }
}

fn cfg_parallel(v: Option<&Value>) -> Option<usize> {
    let n = num(v)? as i64;
    usize::try_from(n).ok().filter(|n| *n > 0)
}

/// The configured profile zone: `HERMES_TIMEZONE`, else `timezone:` in config.yaml; an invalid
/// value warns and falls back to server-local (`hermes_time._timezone_entry`).
pub fn configured_timezone(home: &Path) -> Option<Tz> {
    let name = std::env::var("HERMES_TIMEZONE")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            Config::load(home)
                .ok()?
                .get_str("timezone")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })?;
    let tz = Zone::iana(&name);
    if tz.is_none() {
        tracing::warn!("Invalid timezone '{name}'. Falling back to server local time.");
    }
    tz
}

// --- in-process lock slots (the threading.RLock half of _jobs_lock / _fire_job_lock) ---

struct Slot {
    held: Mutex<bool>,
    cv: Condvar,
}

static SLOTS: LazyLock<Mutex<HashMap<String, Arc<Slot>>>> = LazyLock::new(Default::default);

pub(crate) struct SlotGuard(Arc<Slot>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        *self.0.held.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.cv.notify_one();
    }
}

fn acquire_slot(key: &str, timeout: Option<Duration>) -> Option<SlotGuard> {
    let slot = SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key.to_owned())
        .or_insert_with(|| {
            Arc::new(Slot {
                held: Mutex::new(false),
                cv: Condvar::new(),
            })
        })
        .clone();
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut held = slot.held.lock().unwrap_or_else(|e| e.into_inner());
    while *held {
        match deadline {
            None => held = slot.cv.wait(held).unwrap_or_else(|e| e.into_inner()),
            Some(d) => {
                let left = d.checked_duration_since(Instant::now())?;
                held = slot
                    .cv
                    .wait_timeout(held, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
    }
    *held = true;
    drop(held);
    Some(SlotGuard(slot))
}

/// Poll a non-blocking exclusive `flock` until `timeout`; `Ok(None)` on timeout.
fn flock_with_timeout(path: &Path, timeout: Duration) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// A held fence (`_fire_job_lock`): in-process slot plus `.fire-<uuid5>.lock` flock.
pub struct FireFence {
    _slot: SlotGuard,
    _file: File,
}

type Stamp = (i128, u64, u64);

fn file_stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128);
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(not(unix))]
    let ino = 0;
    Some((mtime, m.len(), ino))
}

/// The profile's cron store. Cheap to share behind an `Arc`; every method is blocking file or
/// SQLite I/O (call from `spawn_blocking` inside async code).
pub struct CronStore {
    home: PathBuf,
    cron_dir: PathBuf,
    clock: Clock,
    settings: RwLock<CronSettings>,
    inflight: Mutex<HashSet<String>>,
    display_home: String,
}

impl std::fmt::Debug for CronStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CronStore")
            .field("cron_dir", &self.cron_dir)
            .finish()
    }
}

impl CronStore {
    /// Store of `home` with the system clock, the configured zone and current config knobs.
    pub fn open(home: &Path) -> Self {
        let clock = Clock::system(configured_timezone(home));
        Self::with_clock(home, clock, CronSettings::load(home))
    }

    /// Store with an injected clock and settings (tests, embedders).
    pub fn with_clock(home: &Path, clock: Clock, settings: CronSettings) -> Self {
        let user_home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .unwrap_or_default();
        CronStore {
            home: home.to_path_buf(),
            cron_dir: home.join("cron"),
            clock,
            settings: RwLock::new(settings),
            inflight: Mutex::new(HashSet::new()),
            display_home: hermes_core::home::display_hermes_home(home, &user_home),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }
    pub fn cron_dir(&self) -> &Path {
        &self.cron_dir
    }
    pub fn jobs_file(&self) -> PathBuf {
        self.cron_dir.join("jobs.json")
    }
    pub fn output_dir(&self) -> PathBuf {
        self.cron_dir.join("output")
    }
    pub fn clock(&self) -> &Clock {
        &self.clock
    }
    /// `display_hermes_home()` for user-facing copy.
    pub fn display_home(&self) -> &str {
        &self.display_home
    }
    pub fn settings(&self) -> CronSettings {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    /// Re-read config/env knobs (the ticker calls this once per tick).
    pub fn reload_settings(&self) {
        *self.settings.write().unwrap_or_else(|e| e.into_inner()) = CronSettings::load(&self.home);
    }
    pub fn set_settings(&self, s: CronSettings) {
        *self.settings.write().unwrap_or_else(|e| e.into_inner()) = s;
    }

    // --- in-flight registry (scheduler `_running_job_ids` for this home) ---

    /// `is_job_running(job_id, home=...)` for this store.
    pub fn is_job_running(&self, job_id: &str) -> bool {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(job_id)
    }
    /// `try_register_running_job`: false when already running here.
    pub fn try_register_running(&self, job_id: &str) -> bool {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id.to_owned())
    }
    pub fn release_running(&self, job_id: &str) {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(job_id);
    }
    /// Job ids running in this process for this home.
    pub fn running_job_ids(&self) -> Vec<String> {
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    // --- directories ---

    fn is_named_profile_path(path: &Path) -> bool {
        let has = |p: &Path| p.components().any(|c| c.as_os_str() == "profiles");
        fs::canonicalize(path).is_ok_and(|p| has(&p)) || has(path)
    }

    /// `_ensure_cron_dir`: never resurrect a deleted named profile home.
    pub(crate) fn ensure_cron_dir(path: &Path) -> io::Result<()> {
        if Self::is_named_profile_path(path) {
            match fs::create_dir(path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                r => r,
            }
        } else {
            fs::create_dir_all(path)
        }
    }

    /// `ensure_dirs`: `cron/` and `cron/output/` with owner-only modes.
    pub fn ensure_dirs(&self) -> io::Result<()> {
        Self::ensure_cron_dir(&self.cron_dir)?;
        let out = self.output_dir();
        Self::ensure_cron_dir(&out)?;
        fsutil::secure_dir(&self.cron_dir, &self.home);
        fsutil::secure_dir(&out, &self.home);
        Ok(())
    }

    // --- jobs.json ---

    /// `_jobs_lock()`: in-process exclusion plus `flock(<cron>/.jobs.lock)`. A flock timeout
    /// (30 s) degrades to in-process locking with an error log, as upstream (#60703).
    pub fn lock_jobs(&self) -> Result<JobsTxn<'_>> {
        let slot = acquire_slot(&format!("jobs::{}", self.cron_dir.display()), None)
            .expect("untimed slot wait always acquires");
        let file = match self
            .ensure_dirs()
            .and_then(|()| flock_with_timeout(&self.cron_dir.join(".jobs.lock"), JOBS_LOCK_TIMEOUT))
        {
            Ok(Some(f)) => Some(f),
            Ok(None) => {
                tracing::error!(
                    "Timed out after 30s waiting for the cron jobs lock ({}) — another process is holding it. Proceeding with in-process locking only so the scheduler stays alive (#60703).",
                    self.cron_dir.join(".jobs.lock").display()
                );
                None
            }
            Err(e) => {
                tracing::warn!(
                    "jobs.json cross-process lock unavailable ({e}); proceeding with in-process lock only"
                );
                None
            }
        };
        Ok(JobsTxn {
            store: self,
            _slot: slot,
            _file: file,
            stamp: None,
        })
    }

    /// `load_jobs()` under its own lock section.
    pub fn load_jobs(&self) -> Result<Vec<Job>> {
        self.lock_jobs()?.load()
    }

    /// `save_jobs(jobs, removed_ids=..., replace=...)` under its own lock section.
    pub fn save_jobs(&self, jobs: Vec<Job>, removed_ids: &[String], replace: bool) -> Result<()> {
        self.lock_jobs()?.save(jobs, removed_ids, replace)
    }

    /// `_fire_job_lock(job_id)`: per-job fence held across external side effects. `None` when
    /// it cannot be taken within 30 s (fail closed).
    pub fn fire_fence(&self, job_id: &str) -> Option<FireFence> {
        let dir = fs::canonicalize(&self.cron_dir).unwrap_or_else(|_| self.cron_dir.clone());
        let key = format!("{}::{job_id}", dir.display());
        let Some(slot) = acquire_slot(&format!("fire::{key}"), Some(JOBS_LOCK_TIMEOUT)) else {
            tracing::error!("Timed out waiting for local fire fence {key}; failing closed");
            return None;
        };
        if let Err(e) = self.ensure_dirs() {
            tracing::error!("Cron fire fence unavailable for {job_id}: {e}");
            return None;
        }
        let name = format!(
            ".fire-{}.lock",
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, key.as_bytes()).simple()
        );
        let path = self.cron_dir.join(name);
        match flock_with_timeout(&path, JOBS_LOCK_TIMEOUT) {
            Ok(Some(file)) => Some(FireFence {
                _slot: slot,
                _file: file,
            }),
            Ok(None) => {
                tracing::error!(
                    "Timed out waiting for fire fence {}; failing closed",
                    path.display()
                );
                None
            }
            Err(e) => {
                tracing::error!("Cron fire fence unavailable for {job_id}: {e}");
                None
            }
        }
    }

    // --- run output ---

    /// `_job_output_dir`: a single safe path component only.
    pub fn job_output_dir(&self, job_id: &str) -> Result<PathBuf> {
        let text = job_id.trim();
        if text.is_empty()
            || text == "."
            || text == ".."
            || text.contains('/')
            || text.contains('\\')
            || Path::new(text).is_absolute()
            || (text.len() >= 2 && text.as_bytes()[1] == b':')
        {
            return Err(CronError::Invalid(format!(
                "Invalid cron job id for output path: {}",
                crate::schedule::py_repr_str(job_id)
            )));
        }
        Ok(self.output_dir().join(text))
    }

    /// `save_job_output`: `<cron>/output/<job>/<YYYY-mm-dd_HH-MM-SS>.md` (0600), then prune.
    pub fn save_job_output(&self, job_id: &str, output: &str) -> Result<PathBuf> {
        self.ensure_dirs()?;
        let dir = self.job_output_dir(job_id)?;
        Self::ensure_cron_dir(&dir)?;
        fsutil::secure_dir(&dir, &self.home);
        let file = dir.join(format!("{}.md", output_stamp(&self.clock.now())));
        fsutil::atomic_write(&file, output.as_bytes(), Mode::Force(0o600))?;
        prune_job_output(&dir, self.settings().output_retention);
        Ok(file)
    }

    // --- liveness markers (`hermes cron status`) ---

    fn write_marker(&self, name: &str, text: &str) {
        if self.ensure_dirs().is_ok() {
            let _ = fsutil::atomic_write(
                &self.cron_dir.join(name),
                text.as_bytes(),
                Mode::Force(0o600),
            );
        }
    }

    fn read_marker(&self, name: &str) -> Option<String> {
        fsutil::read_utf8_sig(&self.cron_dir.join(name)).ok()
    }

    /// `record_ticker_heartbeat`: `<epoch> <pid>` (+ `ticker_last_success` on success).
    pub fn record_ticker_heartbeat(&self, success: bool) {
        let epoch = epoch_now();
        self.write_marker(
            "ticker_heartbeat",
            &format!("{} {}", py_float(epoch), std::process::id()),
        );
        if success {
            self.write_marker("ticker_last_success", &py_float(epoch));
        }
    }

    fn marker_age(&self, name: &str) -> Option<f64> {
        let first: f64 = self
            .read_marker(name)?
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        Some((epoch_now() - first).max(0.0))
    }

    pub fn ticker_heartbeat_age(&self) -> Option<f64> {
        self.marker_age("ticker_heartbeat")
    }
    pub fn ticker_success_age(&self) -> Option<f64> {
        self.marker_age("ticker_last_success")
    }
    /// The writer of this store's heartbeat is still running.
    pub fn ticker_heartbeat_writer_alive(&self) -> bool {
        self.read_marker("ticker_heartbeat").is_some_and(|raw| {
            raw.split_whitespace()
                .nth(1)
                .and_then(|p| p.parse::<i64>().ok())
                .is_some_and(crate::procs::pid_exists)
        })
    }
    pub fn record_ticker_error(&self, message: &str) {
        self.write_marker(
            "ticker_last_error",
            &format!("{}\n{}\n", py_float(epoch_now()), message.trim()),
        );
    }
    pub fn clear_ticker_error(&self) {
        let _ = fs::remove_file(self.cron_dir.join("ticker_last_error"));
    }
    pub fn ticker_last_error(&self) -> Option<String> {
        let raw = self.read_marker("ticker_last_error")?;
        let lines: Vec<&str> = raw.lines().collect();
        if lines.len() < 2 {
            return None;
        }
        Some(lines[1..].join("\n").trim().to_owned()).filter(|s| !s.is_empty())
    }

    /// Profile-local stale-schedule catch-up counter (`catch_up_occurrences`).
    pub fn catch_up_occurrence_count(&self) -> u64 {
        self.read_marker("catch_up_occurrences")
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map_or(0, |n| n.max(0) as u64)
    }
    pub(crate) fn record_catch_up_occurrence(&self) {
        let n = self.catch_up_occurrence_count() + 1;
        self.write_marker("catch_up_occurrences", &n.to_string());
    }

    /// `_append_telemetry_record`: one JSON line in `<cron>/<file>`, best effort.
    pub(crate) fn append_telemetry(&self, file: &str, entry: &Value) {
        if Self::ensure_cron_dir(&self.cron_dir).is_err() {
            return;
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.cron_dir.join(file))
        {
            let _ = writeln!(f, "{}", py_json(entry));
        }
    }

    pub(crate) fn now_iso(&self) -> String {
        isoformat(&self.clock.now())
    }
}

fn epoch_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Python `str(float)`.
fn py_float(f: f64) -> String {
    let s = f.to_string();
    if s.contains('.') || s.contains('e') {
        s
    } else {
        format!("{s}.0")
    }
}

/// `json.dumps(obj)` default separators (`", "`, `": "`), non-ASCII escaped.
pub(crate) fn py_json(v: &Value) -> String {
    let mut out = String::new();
    write_py_json(v, &mut out, true);
    out
}

/// `json.dumps(obj, ensure_ascii=...)` with Python's default separators.
pub(crate) fn py_json_with(v: &Value, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_py_json(v, &mut out, ensure_ascii);
    out
}

fn write_py_json(v: &Value, out: &mut String, ascii: bool) {
    match v {
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, out, ascii);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, item)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_str(k, out, ascii);
                out.push_str(": ");
                write_py_json(item, out, ascii);
            }
            out.push('}');
        }
        Value::String(s) => write_py_str(s, out, ascii),
        other => out.push_str(&other.to_string()),
    }
}

fn write_py_str(s: &str, out: &mut String, ascii: bool) {
    if !ascii {
        out.push_str(&Value::String(s.to_owned()).to_string());
        return;
    }
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `_prune_job_output`: keep the newest `keep` `*.md` files (lexical = chronological).
pub fn prune_job_output(dir: &Path, keep: i64) -> usize {
    if keep <= 0 {
        return 0;
    }
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let mut files: Vec<(String, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.ends_with(".md").then(|| (name, e.path()))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let mut deleted = 0;
    for (name, path) in files.into_iter().skip(keep as usize) {
        match fs::remove_file(&path) {
            Ok(()) => deleted += 1,
            Err(e) => tracing::debug!("Failed to prune cron output {name}: {e}"),
        }
    }
    deleted
}

/// An open `_jobs_lock()` section. Load and save inside one section; drop releases the locks.
pub struct JobsTxn<'a> {
    store: &'a CronStore,
    _slot: SlotGuard,
    _file: Option<File>,
    stamp: Option<Stamp>,
}

enum Parsed {
    Ok(Value, bool),
}

/// Strict JSON, else Python `strict=False` (raw control characters inside strings) plus the
/// `NaN`/`Infinity` tokens Python accepts.
fn parse_jobs_text(raw: &str) -> std::result::Result<Parsed, String> {
    match serde_json::from_str::<Value>(raw) {
        Ok(v) => Ok(Parsed::Ok(v, false)),
        Err(first) => serde_json::from_str::<Value>(&lenient(raw))
            .map(|v| Parsed::Ok(v, true))
            .map_err(|_| first.to_string()),
    }
}

fn lenient(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_str = false;
    let mut escaped = false;
    let mut chars = raw.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if in_str {
            if escaped {
                escaped = false;
                out.push(c);
            } else if c == '\\' {
                escaped = true;
                out.push(c);
            } else if c == '"' {
                in_str = false;
                out.push(c);
            } else if (c as u32) < 0x20 {
                out.push_str(&format!("\\u{:04x}", c as u32));
            } else {
                out.push(c);
            }
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            continue;
        }
        let rest = &raw[i..];
        let token = ["-Infinity", "Infinity", "NaN"]
            .into_iter()
            .find(|t| rest.starts_with(t));
        if let Some(t) = token {
            out.push_str("null");
            for _ in 1..t.chars().count() {
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn read_jobs_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).map_err(|e| {
        tracing::error!("IOError reading jobs.json: {e}");
        CronError::Store(format!("Failed to read cron database: {e}"))
    })?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    String::from_utf8(bytes.to_vec())
        .map_err(|e| CronError::Store(format!("Cron database corrupted and unrepairable: {e}")))
}

fn type_name(v: &Value) -> &'static str {
    crate::schedule::py_type_name(v)
}

impl JobsTxn<'_> {
    pub fn store(&self) -> &CronStore {
        self.store
    }

    /// `load_jobs()`: tolerant parse plus the upstream auto-repairs (bare list, id-keyed map,
    /// junk entries, bad `repeat.completed`), persisted immediately.
    pub fn load(&mut self) -> Result<Vec<Job>> {
        let path = self.store.jobs_file();
        self.store.ensure_dirs()?;
        let pre_read = file_stamp(&path);
        if !path.exists() {
            self.stamp = None;
            return Ok(Vec::new());
        }
        let raw = read_jobs_file(&path)?;
        let Parsed::Ok(data, strict_retry) = parse_jobs_text(&raw).map_err(|e| {
            tracing::error!("Failed to auto-repair jobs.json: {e}");
            CronError::Store(format!("Cron database corrupted and unrepairable: {e}"))
        })?;
        let mut repair: Option<String> =
            strict_retry.then(|| "had invalid control characters".into());
        let mut notes: Vec<String> = Vec::new();
        let mut unmergeable = false;
        let entries: Vec<Value> = match data {
            Value::Object(mut map) => match map.remove("jobs").unwrap_or(Value::Array(vec![])) {
                Value::Array(a) => a,
                Value::Object(keyed) => {
                    let skipped: Vec<String> = keyed
                        .iter()
                        .filter(|(_, v)| !v.is_object())
                        .map(|(k, _)| crate::schedule::py_repr_str(k))
                        .collect();
                    if !skipped.is_empty() {
                        notes.push(format!(
                            "Skipping {} non-dict entr{} in id-keyed jobs map: {}",
                            skipped.len(),
                            if skipped.len() == 1 { "y" } else { "ies" },
                            skipped.join(", ")
                        ));
                    }
                    repair = Some("id-keyed jobs map flattened to list".into());
                    unmergeable = true;
                    keyed
                        .into_iter()
                        .filter_map(|(k, v)| match v {
                            Value::Object(mut m) => {
                                if !crate::jobs::truthy(m.get("id")) {
                                    m.insert("id".into(), Value::String(k));
                                }
                                Some(Value::Object(m))
                            }
                            _ => None,
                        })
                        .collect()
                }
                other => {
                    notes.push(format!(
                        "Replacing invalid jobs.json 'jobs' field ({}) with an empty list",
                        type_name(&other)
                    ));
                    repair = Some("invalid jobs field replaced with list".into());
                    unmergeable = true;
                    Vec::new()
                }
            },
            Value::Array(a) => {
                repair = Some("bare list wrapped as dict".into());
                a
            }
            other => {
                return Err(CronError::Store(format!(
                    "Cron database corrupted: expected {{'jobs': [...]}}, got {}",
                    type_name(&other)
                )));
            }
        };
        let junk: Vec<&'static str> = entries
            .iter()
            .filter(|j| !j.is_object())
            .map(type_name)
            .collect();
        if !junk.is_empty() {
            let mut kinds: Vec<&str> = junk.clone();
            kinds.sort_unstable();
            kinds.dedup();
            notes.push(format!(
                "Skipping {} non-object entr{} in jobs.json (types: {})",
                junk.len(),
                if junk.len() == 1 { "y" } else { "ies" },
                kinds.join(", ")
            ));
            repair.get_or_insert_with(|| "non-object entries dropped".into());
        }
        let mut jobs: Vec<Job> = entries
            .into_iter()
            .filter_map(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .collect();
        for job in &mut jobs {
            let Some(Value::Object(rep)) = job.get_mut("repeat") else {
                continue;
            };
            let Some(completed) = rep.get("completed") else {
                continue;
            };
            let ok = completed.as_i64().is_some_and(|n| n >= 0) && completed.is_i64()
                || completed.is_u64();
            if !ok {
                let fixed = match completed {
                    Value::Bool(b) => i64::from(*b),
                    Value::Number(n) => n
                        .as_i64()
                        .or_else(|| {
                            n.as_f64()
                                .filter(|f| f.is_finite())
                                .map(|f| f.trunc() as i64)
                        })
                        .unwrap_or(0),
                    Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
                    _ => 0,
                }
                .max(0);
                rep.insert("completed".into(), Value::from(fixed));
                repair.get_or_insert_with(|| "invalid repeat.completed normalized".into());
            }
        }
        if let Some(repair) = repair {
            for note in &notes {
                tracing::warn!("{note}");
            }
            let replace = unmergeable && self.peek()?.is_none();
            match self.save(jobs.clone(), &[], replace) {
                Ok(()) => tracing::warn!("Auto-repaired jobs.json ({repair})"),
                Err(CronError::Io(e)) => {
                    tracing::warn!("jobs.json repair ({repair}) not persisted: {e}")
                }
                Err(e) => return Err(e),
            }
            self.stamp = None;
            return Ok(jobs);
        }
        self.stamp = pre_read;
        Ok(jobs)
    }

    /// `_peek_jobs_unlocked`: repair-free read; `None` when corrupt.
    fn peek(&self) -> Result<Option<Vec<Value>>> {
        let path = self.store.jobs_file();
        if !path.exists() {
            return Ok(Some(Vec::new()));
        }
        let Ok(raw) = read_jobs_file(&path) else {
            return Ok(None);
        };
        Ok(match parse_jobs_text(&raw) {
            Ok(Parsed::Ok(Value::Object(mut m), _)) => match m.remove("jobs") {
                None => Some(Vec::new()),
                Some(Value::Array(a)) => Some(a),
                Some(_) => None,
            },
            Ok(Parsed::Ok(Value::Array(a), _)) => Some(a),
            _ => None,
        })
    }

    /// `_unmerged_disk_jobs`: on-disk jobs missing from `jobs` and not intentionally removed.
    fn unmerged(&self, jobs: &[Job], removed: &[String]) -> Result<Vec<Job>> {
        if self.stamp.is_some() && file_stamp(&self.store.jobs_file()) == self.stamp {
            return Ok(Vec::new());
        }
        let Some(disk) = self.peek()? else {
            return Err(CronError::Store(format!(
                "Cron database corrupted; refusing to overwrite {}",
                self.store.jobs_file().display()
            )));
        };
        let mut seen: HashSet<String> = jobs
            .iter()
            .filter_map(|j| id_text(j.get("id")))
            .chain(removed.iter().filter(|s| !s.is_empty()).cloned())
            .collect();
        let mut recovered = Vec::new();
        for d in disk {
            let Value::Object(m) = d else { continue };
            let Some(id) = id_text(m.get("id")) else {
                continue;
            };
            if seen.insert(id) {
                recovered.push(m);
            }
        }
        Ok(recovered)
    }

    /// `_save_jobs_unlocked`: shrink-merge guard, atomic 0600 rewrite of
    /// `{"jobs": [...], "updated_at": now}` (indent 2, non-ASCII kept).
    pub fn save(&mut self, mut jobs: Vec<Job>, removed: &[String], replace: bool) -> Result<()> {
        let path = self.store.jobs_file();
        self.store.ensure_dirs()?;
        for attempt in 0..=SAVE_JOBS_MERGE_ATTEMPTS {
            if !replace {
                let recovered = self.unmerged(&jobs, removed)?;
                if !recovered.is_empty() {
                    let ids: Vec<Value> = recovered
                        .iter()
                        .map(|j| j.get("id").cloned().unwrap_or(Value::Null))
                        .collect();
                    tracing::warn!(
                        "Preserved {} cron job(s) present on disk but missing from the in-memory save payload (concurrent create under degraded lock or stale writer) (#80624): {:?}",
                        recovered.len(),
                        ids
                    );
                    jobs.extend(recovered);
                }
            }
            let mut doc = Map::new();
            doc.insert(
                "jobs".into(),
                Value::Array(jobs.iter().cloned().map(Value::Object).collect()),
            );
            doc.insert("updated_at".into(), Value::String(self.store.now_iso()));
            let payload =
                serde_json::to_vec_pretty(&Value::Object(doc)).map_err(io::Error::other)?;
            if !replace
                && attempt < SAVE_JOBS_MERGE_ATTEMPTS
                && !self.unmerged(&jobs, removed)?.is_empty()
            {
                continue;
            }
            fsutil::atomic_write(&path, &payload, Mode::Force(0o600))?;
            #[cfg(unix)]
            if let Ok(dir) = File::open(
                fsutil::publish_path(&path)
                    .parent()
                    .unwrap_or(Path::new(".")),
            ) {
                let _ = dir.sync_all();
            }
            fsutil::secure_file(&path, &self.store.home);
            // ponytail: no root-writer chown back to the store owner (needs euid); upgrade path:
            // libc::geteuid + std::os::unix::fs::chown like `_preserve_file_ownership`.
            self.stamp = None;
            return Ok(());
        }
        Ok(())
    }
}

pub(crate) fn id_text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(false) => None,
        Value::Number(n) if n.as_f64() == Some(0.0) => None,
        other => Some(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_parse_handles_control_chars_and_nan() {
        let raw = "{\"jobs\": [{\"id\": \"a\", \"prompt\": \"line\u{1}x\", \"repeat\": {\"completed\": Infinity}}]}";
        let Parsed::Ok(v, retried) = parse_jobs_text(raw).unwrap();
        assert!(retried);
        assert_eq!(v["jobs"][0]["prompt"], "line\u{1}x");
        assert!(v["jobs"][0]["repeat"]["completed"].is_null());
    }

    #[test]
    fn py_json_escapes_like_python() {
        let v = serde_json::json!({"a": "é\n", "b": [1, 2.5]});
        assert_eq!(py_json(&v), "{\"a\": \"\\u00e9\\n\", \"b\": [1, 2.5]}");
        assert_eq!(
            py_json_with(&v, false),
            "{\"a\": \"é\\n\", \"b\": [1, 2.5]}"
        );
    }
}
