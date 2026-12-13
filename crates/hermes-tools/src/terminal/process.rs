//! Background process registry (`terminal_backends/process_registry*.py`): tracked
//! `terminal(background=true)` processes with a rolling 200K output buffer, poll/log/wait/kill,
//! stdin write/submit/close, watch patterns with rate limits, heartbeats, completion
//! notifications, completion receipts under `logs/process-results/` and the `processes.json`
//! crash checkpoint (upstream format).

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::redact::{Redact, redact_sensitive_text};
use hermes_core::pyjson;

pub const MAX_OUTPUT_CHARS: usize = 200_000;
pub const COMPLETION_OUTPUT_CHARS: usize = 2000;
const FINISHED_TTL_SECONDS: f64 = 1800.0;
const MAX_PROCESSES: usize = 64;
pub const WATCH_MIN_INTERVAL_SECONDS: f64 = 15.0;
pub const WATCH_STRIKE_LIMIT: u32 = 3;
pub const WATCH_LIFETIME_MAX_HITS: u32 = 8;
pub const HEARTBEAT_MIN_SECONDS: u64 = 60;
const HEARTBEAT_TICK: Duration = Duration::from_secs(5);
const WATCH_GLOBAL_MAX_PER_WINDOW: u32 = 15;
const WATCH_GLOBAL_WINDOW_SECONDS: f64 = 10.0;
const WATCH_GLOBAL_COOLDOWN_SECONDS: f64 = 30.0;
const RESULT_RETENTION_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
const MAX_RETAINED_RESULTS: usize = 64;
const HEARTBEAT_OUTPUT_CHARS: usize = 2000;

/// One tracked background process.
pub struct Session {
    pub id: String,
    pub command: String,
    pub task_id: String,
    pub owner_task_id: String,
    pub session_key: String,
    pub parent_session_id: String,
    pub pid: Option<u32>,
    pub cwd: Option<String>,
    pub started_at: f64,
    pub persist_on_release: bool,
    pub pty: bool,
    /// Why a `pty=true` local spawn runs in pipe mode instead (`""` = it did not fall back).
    pub pty_fallback: String,
    /// Host process (no `docker exec` prefix).
    pub local: bool,
    state: Mutex<SessionState>,
    done: Condvar,
    stdin: Mutex<Option<Box<dyn Write + Send>>>,
    child: Mutex<Option<Proc>>,
}

/// The OS process behind a session.
enum Proc {
    Std(Child),
    #[cfg(windows)]
    Pty(super::conpty::PtyChild),
}

impl Proc {
    /// Block until it exits; its exit code.
    fn wait(&mut self) -> Option<i32> {
        match self {
            Proc::Std(c) => c.wait().ok().map(exit_code_of),
            #[cfg(windows)]
            Proc::Pty(c) => c.wait(),
        }
    }

    fn kill(&mut self) {
        match self {
            Proc::Std(c) => {
                let _ = c.kill();
            }
            #[cfg(windows)]
            Proc::Pty(c) => c.kill(),
        }
    }
}

type Reader = Option<Box<dyn Read + Send>>;

/// A freshly spawned process and its pipes.
struct Spawned {
    proc: Proc,
    pid: u32,
    stdin: Option<Box<dyn Write + Send>>,
    stdout: Reader,
    stderr: Reader,
}

impl Spawned {
    fn std(mut child: Child) -> Spawned {
        Spawned {
            pid: child.id(),
            stdin: child
                .stdin
                .take()
                .map(|s| Box::new(s) as Box<dyn Write + Send>),
            stdout: child
                .stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            stderr: child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            proc: Proc::Std(child),
        }
    }
}

/// `script` gives `bash -c <script>` a terminal (stdin piped in as its keyboard).
#[cfg(unix)]
fn spawn_pty(script: &str, env: &[(String, String)]) -> std::io::Result<Spawned> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new("script");
    if cfg!(target_os = "macos") {
        cmd.args(["-q", "/dev/null", "bash", "-c", script]);
    } else {
        cmd.args([
            "-qfec",
            &format!("bash -c {}", crate::terminal::shell_quote(script)),
            "/dev/null",
        ]);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .process_group(0);
    Ok(Spawned::std(cmd.spawn()?))
}

/// A ConPTY console runs `bash -c <script>` (upstream: pywinpty).
#[cfg(windows)]
fn spawn_pty(script: &str, env: &[(String, String)]) -> std::io::Result<Spawned> {
    let p = super::conpty::spawn(&["bash", "-c", script], env, None)?;
    Ok(Spawned {
        proc: Proc::Pty(p.child),
        pid: p.pid,
        stdin: Some(Box::new(p.input)),
        stdout: Some(Box::new(p.output)),
        stderr: None,
    })
}

#[derive(Default)]
struct SessionState {
    exited: bool,
    exited_at: f64,
    exit_code: Option<i32>,
    completion_reason: String,
    termination_source: String,
    output: String,
    total_output_chars: usize,
    notify_on_complete: bool,
    completion_output_chars: usize,
    watch_patterns: Vec<String>,
    heartbeat_seconds: u64,
    heartbeat_last: f64,
    heartbeat_total_at_last: usize,
    heartbeat_seq: u64,
    watch_hits: u32,
    watch_suppressed: u32,
    watch_disabled: bool,
    watch_cooldown_until: f64,
    watch_strike_candidate: bool,
    watch_consecutive_strikes: u32,
    handoff_note: String,
    /// The finish bookkeeping (receipt, checkpoint, notification) is done: waiters may return.
    published: bool,
}

impl Session {
    fn append(&self, text: &str) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.output.push_str(text);
        s.total_output_chars += text.chars().count();
        let n = s.output.chars().count();
        if n > MAX_OUTPUT_CHARS {
            let cut = s
                .output
                .char_indices()
                .nth(n - MAX_OUTPUT_CHARS)
                .map_or(0, |(i, _)| i);
            s.output.drain(..cut);
        }
    }

    fn tail(&self, n: usize) -> String {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        tail_chars(&crate::terminal::strip_ansi(&s.output), n)
    }

    pub fn exited(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).exited
    }

    fn exit_fields(&self) -> Map<String, Value> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut m = Map::new();
        m.insert(
            "exit_code".into(),
            s.exit_code.map_or(Value::Null, Value::from),
        );
        m.insert(
            "completion_reason".into(),
            s.completion_reason.clone().into(),
        );
        m.insert(
            "termination_source".into(),
            s.termination_source.clone().into(),
        );
        m
    }

    fn completion_output(&self) -> Map<String, Value> {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let limit = if s.completion_output_chars > 0 {
            s.completion_output_chars
        } else {
            COMPLETION_OUTPUT_CHARS
        };
        let total = s.output.chars().count();
        let mut m = Map::new();
        m.insert(
            "output".into(),
            tail_chars(&crate::terminal::strip_ansi(&s.output), limit).into(),
        );
        if total > limit {
            m.insert("output_cut".into(), (total - limit).into());
        }
        m
    }

    pub fn notify_on_complete(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notify_on_complete
    }

    pub fn set_notify(&self, notify: bool, completion_chars: usize) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.notify_on_complete = notify;
        if completion_chars > 0 {
            s.completion_output_chars = completion_chars;
        }
    }

    pub fn set_watch_patterns(&self, p: Vec<String>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .watch_patterns = p;
    }
}

fn tail_chars(s: &str, n: usize) -> String {
    let total = s.chars().count();
    if total <= n {
        s.to_owned()
    } else {
        s.chars().skip(total - n).collect()
    }
}

#[derive(Default)]
struct GlobalWatch {
    window_start: f64,
    window_hits: u32,
    tripped_until: f64,
    suppressed_during_trip: u32,
}

/// Process-wide registry.
#[derive(Default)]
pub struct ProcessRegistry {
    running: Mutex<HashMap<String, Arc<Session>>>,
    finished: Mutex<Vec<Arc<Session>>>,
    queue: Mutex<VecDeque<Value>>,
    consumed: Mutex<std::collections::HashSet<String>>,
    global_watch: Mutex<GlobalWatch>,
    heartbeat_started: std::sync::OnceLock<()>,
    /// Hermes home owning checkpoint/receipts (set on first spawn).
    home: Mutex<Option<PathBuf>>,
}

pub fn not_found(id: &str) -> Value {
    json!({"status": "not_found", "error": format!("No process with ID {id}")})
}

/// `_redact_process_result`: secrets out of output fields.
pub fn redact_result(mut v: Value) -> Value {
    if let Some(m) = v.as_object_mut() {
        for k in ["output", "output_preview", "command"] {
            if let Some(Value::String(s)) = m.get(k) {
                let r = redact_sensitive_text(s, Redact::default());
                m.insert(k.into(), r.into());
            }
        }
        if let Some(Value::Array(list)) = m.get_mut("processes") {
            for p in list.iter_mut() {
                *p = redact_result(p.take());
            }
        }
    }
    v
}

fn new_id() -> String {
    format!("proc_{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// Spawn parameters.
pub struct Spawn<'a> {
    pub command: &'a str,
    pub cwd: Option<&'a str>,
    pub task_id: &'a str,
    pub owner_task_id: &'a str,
    pub session_key: &'a str,
    pub parent_session_id: &'a str,
    pub persist_on_release: bool,
    pub pty: bool,
    pub env: Vec<(String, String)>,
    /// argv prefix for non-local backends (`docker exec -i <cid>`); empty = host.
    pub exec_prefix: Vec<String>,
    pub home: &'a Path,
}

impl ProcessRegistry {
    fn home(&self) -> Option<PathBuf> {
        self.home.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Spawn a tracked process (pipe mode; `pty` gives a local process a terminal: `script` on
    /// Unix, ConPTY on Windows). A failed PTY spawn runs in pipe mode and records why
    /// (`pty_fallback`), like upstream's `spawn_local`.
    pub fn spawn(self: &Arc<Self>, sp: Spawn) -> Result<Arc<Session>, String> {
        *self.home.lock().unwrap_or_else(|e| e.into_inner()) = Some(sp.home.to_path_buf());
        let body = match sp.cwd {
            Some(c) => format!(
                "builtin cd -- {} || exit 126\n{}",
                crate::terminal::shell_quote(c),
                sp.command
            ),
            None => sp.command.to_owned(),
        };
        let script = format!("exec 2>&1\n{body}");
        let local = sp.exec_prefix.is_empty();
        let mut pty_fallback = String::new();
        let mut pty = None;
        if sp.pty && local {
            match spawn_pty(&script, &sp.env) {
                Ok(p) => pty = Some(p),
                Err(e) => pty_fallback = format!("the PTY spawn failed ({e})"),
            }
        }
        let is_pty = pty.is_some();
        let spawned = match pty {
            Some(p) => p,
            None => {
                let mut argv: Vec<String> = sp.exec_prefix.clone();
                argv.extend(["bash".into(), "-c".into(), script]);
                let mut cmd = Command::new(&argv[0]);
                // Upstream: a pipe-mode spawn reads /dev/null; only a PTY session takes input.
                cmd.args(&argv[1..])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                if local {
                    cmd.env_clear().envs(sp.env.iter().map(|(k, v)| (k, v)));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    cmd.process_group(0);
                }
                Spawned::std(cmd.spawn().map_err(|e| e.to_string())?)
            }
        };
        let Spawned {
            proc,
            pid,
            stdin,
            stdout,
            stderr,
        } = spawned;
        let session = Arc::new(Session {
            id: new_id(),
            command: sp.command.to_owned(),
            task_id: sp.task_id.to_owned(),
            owner_task_id: if sp.owner_task_id.is_empty() {
                sp.task_id.to_owned()
            } else {
                sp.owner_task_id.to_owned()
            },
            session_key: sp.session_key.to_owned(),
            parent_session_id: sp.parent_session_id.to_owned(),
            pid: Some(pid),
            cwd: sp.cwd.map(str::to_owned),
            started_at: hermes_core::now(),
            persist_on_release: sp.persist_on_release,
            pty: is_pty,
            pty_fallback,
            local,
            state: Mutex::new(SessionState {
                completion_reason: "exited".into(),
                heartbeat_last: hermes_core::now(),
                ..Default::default()
            }),
            done: Condvar::new(),
            stdin: Mutex::new(stdin),
            child: Mutex::new(Some(proc)),
        });
        self.prune();
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.id.clone(), session.clone());
        self.write_checkpoint();
        for (pipe, is_main) in [(stdout, true), (stderr, false)] {
            let Some(mut pipe) = pipe else { continue };
            let (reg, s) = (self.clone(), session.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let mut pending: Vec<u8> = Vec::new();
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            pending.extend_from_slice(&buf[..n]);
                            let valid = match std::str::from_utf8(&pending) {
                                Ok(_) => pending.len(),
                                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                                Err(_) => pending.len(),
                            };
                            let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
                            pending.drain(..valid);
                            if !s.exited() {
                                s.append(&text);
                                reg.check_watch_patterns(&s, &text);
                            }
                        }
                    }
                }
                if !pending.is_empty() {
                    s.append(&String::from_utf8_lossy(&pending));
                }
                if is_main {
                    let code = s
                        .child
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                        .and_then(Proc::wait);
                    reg.finish(&s, code, "exited", "");
                }
            });
        }
        Ok(session)
    }

    /// `arm_heartbeat` → effective interval.
    pub fn arm_heartbeat(self: &Arc<Self>, s: &Session, seconds: u64) -> u64 {
        let seconds = seconds.max(HEARTBEAT_MIN_SECONDS);
        {
            let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            st.heartbeat_seconds = seconds;
            st.heartbeat_last = hermes_core::now();
        }
        let reg = self.clone();
        self.heartbeat_started.get_or_init(move || {
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(HEARTBEAT_TICK);
                    let t = hermes_core::now();
                    let due: Vec<Arc<Session>> = reg
                        .running
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .values()
                        .filter(|s| {
                            let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.heartbeat_seconds > 0
                                && !st.exited
                                && t - st.heartbeat_last >= st.heartbeat_seconds as f64
                        })
                        .cloned()
                        .collect();
                    for s in due {
                        reg.emit_heartbeat(&s, t);
                    }
                }
            });
        });
        seconds
    }

    fn event_base(s: &Session) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "event_id".into(),
            uuid::Uuid::new_v4().simple().to_string().into(),
        );
        m.insert("started_at".into(), s.started_at.into());
        m.insert(
            "parent_session_id".into(),
            s.parent_session_id.clone().into(),
        );
        m.insert("session_id".into(), s.id.clone().into());
        m.insert("session_key".into(), s.session_key.clone().into());
        m.insert("task_id".into(), s.task_id.clone().into());
        m.insert("owner_task_id".into(), s.owner_task_id.clone().into());
        m.insert("command".into(), s.command.clone().into());
        for k in [
            "platform",
            "chat_id",
            "user_id",
            "user_name",
            "thread_id",
            "message_id",
        ] {
            m.insert(k.into(), "".into());
        }
        m
    }

    fn push(&self, v: Value) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(redact_result(v));
    }

    fn emit_heartbeat(&self, s: &Session, t: f64) {
        let (output, interval, seq) = {
            let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            st.heartbeat_last = t;
            let delta = st
                .total_output_chars
                .saturating_sub(st.heartbeat_total_at_last);
            let out = if delta > 0 {
                tail_chars(&st.output, delta)
            } else {
                String::new()
            };
            st.heartbeat_total_at_last = st.total_output_chars;
            if out.is_empty() {
                return;
            }
            st.heartbeat_seq += 1;
            (out, st.heartbeat_seconds, st.heartbeat_seq)
        };
        let total = output.chars().count();
        let omitted = total.saturating_sub(HEARTBEAT_OUTPUT_CHARS);
        let mut m = Self::event_base(s);
        m.insert("type".into(), "heartbeat".into());
        m.insert("seq".into(), seq.into());
        m.insert("interval".into(), interval.into());
        m.insert("elapsed".into(), ((t - s.started_at) as i64).into());
        m.insert(
            "output".into(),
            tail_chars(&output, HEARTBEAT_OUTPUT_CHARS).into(),
        );
        m.insert("omitted".into(), omitted.into());
        m.insert("started_at".into(), s.started_at.into());
        self.push(Value::Object(m));
    }

    fn global_admit(&self, t: f64) -> bool {
        let mut g = self.global_watch.lock().unwrap_or_else(|e| e.into_inner());
        let mut events = Vec::new();
        if g.tripped_until > 0.0 && t >= g.tripped_until {
            let suppressed = g.suppressed_during_trip;
            g.tripped_until = 0.0;
            g.suppressed_during_trip = 0;
            g.window_start = t;
            g.window_hits = 0;
            if suppressed > 0 {
                events.push(global_event("watch_overflow_released", &format!("Watch-pattern notifications resumed. {suppressed} match event(s) were suppressed during the flood."), Some(suppressed)));
            }
        }
        let admit = if g.tripped_until > 0.0 && t < g.tripped_until {
            g.suppressed_during_trip += 1;
            false
        } else {
            if t - g.window_start >= WATCH_GLOBAL_WINDOW_SECONDS {
                g.window_start = t;
                g.window_hits = 0;
            }
            let admit = g.window_hits < WATCH_GLOBAL_MAX_PER_WINDOW;
            if admit {
                g.window_hits += 1;
            } else {
                g.tripped_until = t + WATCH_GLOBAL_COOLDOWN_SECONDS;
                g.suppressed_during_trip += 1;
                events.push(global_event(
                    "watch_overflow_tripped",
                    &format!("Watch-pattern overflow: >{WATCH_GLOBAL_MAX_PER_WINDOW} notifications in {}s across all processes. Suppressing further watch_match events for {}s.", WATCH_GLOBAL_WINDOW_SECONDS as i64, WATCH_GLOBAL_COOLDOWN_SECONDS as i64),
                    None,
                ));
            }
            admit
        };
        drop(g);
        for e in events {
            self.push(e);
        }
        admit
    }

    fn check_watch_patterns(&self, s: &Session, text: &str) {
        let patterns = {
            let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.watch_patterns.is_empty() || st.watch_disabled || st.exited {
                return;
            }
            st.watch_patterns.clone()
        };
        let hits: Vec<(String, String)> = text
            .lines()
            .filter_map(|l| {
                patterns
                    .iter()
                    .find(|p| l.contains(p.as_str()))
                    .map(|p| (p.clone(), l.trim_end().to_owned()))
            })
            .collect();
        if hits.is_empty() {
            return;
        }
        let t = hermes_core::now();
        let (suppressed, lifetime_exhausted) = {
            let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.watch_cooldown_until > 0.0 && t < st.watch_cooldown_until {
                st.watch_suppressed += hits.len() as u32;
                if st.watch_strike_candidate {
                    return;
                }
                st.watch_strike_candidate = true;
                st.watch_consecutive_strikes += 1;
                if st.watch_consecutive_strikes < WATCH_STRIKE_LIMIT {
                    return;
                }
                st.watch_disabled = true;
                st.notify_on_complete = true;
                let sup = st.watch_suppressed;
                drop(st);
                self.emit_watch_disabled(s, sup, &format!("{WATCH_STRIKE_LIMIT} consecutive rate-limit windows triggered (min spacing {}s). ", WATCH_MIN_INTERVAL_SECONDS as i64));
                return;
            }
            if st.watch_cooldown_until > 0.0 && !st.watch_strike_candidate {
                st.watch_consecutive_strikes = 0;
            }
            st.watch_strike_candidate = false;
            st.watch_cooldown_until = t + WATCH_MIN_INTERVAL_SECONDS;
            st.watch_hits += 1;
            let sup = st.watch_suppressed;
            st.watch_suppressed = 0;
            let exhausted = st.watch_hits >= WATCH_LIFETIME_MAX_HITS;
            if exhausted {
                st.watch_disabled = true;
                st.notify_on_complete = true;
            }
            (sup, exhausted)
        };
        let mut output = hits
            .iter()
            .take(20)
            .map(|h| h.1.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if output.chars().count() > 2000 {
            output = output.chars().take(2000).collect::<String>() + "\n...(truncated)";
        }
        if self.global_admit(t) {
            let mut m = Self::event_base(s);
            m.insert("type".into(), "watch_match".into());
            m.insert("pattern".into(), hits[0].0.clone().into());
            m.insert("output".into(), output.into());
            m.insert("suppressed".into(), suppressed.into());
            self.push(Value::Object(m));
        }
        if lifetime_exhausted {
            self.emit_watch_disabled(
                s,
                0,
                &format!(
                    "reached the lifetime cap of {WATCH_LIFETIME_MAX_HITS} delivered matches. "
                ),
            );
        }
    }

    fn emit_watch_disabled(&self, s: &Session, suppressed: u32, why: &str) {
        let mut m = Self::event_base(s);
        m.insert("type".into(), "watch_disabled".into());
        m.insert("suppressed".into(), suppressed.into());
        m.insert(
            "message".into(),
            format!("Watch patterns disabled for process {} — {why}Falling back to notify_on_complete semantics; you'll get exactly one notification when the process exits.", s.id).into(),
        );
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Value::Object(m));
    }

    fn finish(&self, s: &Arc<Session>, code: Option<i32>, reason: &str, source: &str) {
        {
            let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.exited {
                return;
            }
            st.exited = true;
            st.exited_at = hermes_core::now();
            st.exit_code = code;
            st.completion_reason = reason.into();
            if !source.is_empty() {
                st.termination_source = source.into();
            }
        }
        // Publish to `finished` before leaving `running`, so `get()` never misses the session.
        let mut fin = self.finished.lock().unwrap_or_else(|e| e.into_inner());
        let was_running = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&s.id)
            .is_some();
        if was_running {
            fin.push(s.clone());
        }
        drop(fin);
        if was_running {
            self.save_result(s);
            *s.stdin.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.write_checkpoint();
            if s.notify_on_complete() {
                let mut m = Map::new();
                m.insert("type".into(), "completion".into());
                m.insert("session_id".into(), s.id.clone().into());
                m.insert("session_key".into(), s.session_key.clone().into());
                m.insert("task_id".into(), s.task_id.clone().into());
                m.insert("owner_task_id".into(), s.owner_task_id.clone().into());
                m.insert("command".into(), s.command.clone().into());
                let note = s
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .handoff_note
                    .clone();
                if !note.is_empty() {
                    m.insert("handoff_note".into(), note.into());
                }
                m.extend(s.exit_fields());
                m.extend(s.completion_output());
                m.insert("started_at".into(), s.started_at.into());
                self.push(Value::Object(m));
            }
        }
        s.state.lock().unwrap_or_else(|e| e.into_inner()).published = true;
        s.done.notify_all();
    }

    /// Completion/watch/heartbeat events for the agent loop (`drain_notifications`).
    pub fn drain_notifications(&self, session_key: Option<&str>) -> Vec<Value> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let consumed = self.consumed.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        q.retain(|e| {
            let mine = session_key.is_none_or(|k| {
                e.get("session_key")
                    .and_then(Value::as_str)
                    .is_none_or(|sk| sk.is_empty() || sk == k)
            });
            if !mine {
                return true;
            }
            let skip = e.get("type").and_then(Value::as_str) == Some("completion")
                && e.get("session_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| consumed.contains(id));
            if !skip {
                out.push(e.clone());
            }
            false
        });
        out
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        if let Some(s) = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
        {
            return Some(s.clone());
        }
        self.finished
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|s| s.id == id)
            .cloned()
    }

    /// Unique-prefix resolution (`'4dae'` → `proc_4dae56ca81f6`).
    pub fn resolve(&self, id: &str) -> Option<Arc<Session>> {
        if let Some(s) = self.get(id) {
            return Some(s);
        }
        let mut all: Vec<Arc<Session>> = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        all.extend(
            self.finished
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .cloned(),
        );
        let m: Vec<Arc<Session>> = all
            .into_iter()
            .filter(|s| {
                s.id.starts_with(id)
                    || s.id
                        .strip_prefix("proc_")
                        .is_some_and(|r| r.starts_with(id))
            })
            .collect();
        (m.len() == 1).then(|| m[0].clone())
    }

    fn status_head(s: &Session) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("session_id".into(), s.id.clone().into());
        m.insert("command".into(), s.command.clone().into());
        m.insert(
            "status".into(),
            if s.exited() { "exited" } else { "running" }.into(),
        );
        m
    }

    pub fn poll(&self, id: &str, acknowledge: bool) -> Value {
        let Some(s) = self.get(id) else {
            return not_found(id);
        };
        let mut m = Self::status_head(&s);
        m.insert("pid".into(), s.pid.map_or(Value::Null, Value::from));
        m.insert(
            "uptime_seconds".into(),
            ((hermes_core::now() - s.started_at) as i64).into(),
        );
        m.insert("output_preview".into(), s.tail(1000).into());
        if s.exited() {
            m.extend(s.exit_fields());
            if acknowledge {
                self.consumed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(s.id.clone());
            }
        }
        Value::Object(m)
    }

    pub fn read_log(&self, id: &str, offset: Option<i64>, limit: i64) -> Value {
        let Some(s) = self.get(id) else {
            return not_found(id);
        };
        let full =
            crate::terminal::strip_ansi(&s.state.lock().unwrap_or_else(|e| e.into_inner()).output);
        let lines = crate::fuzzy_match::splitlines(&full);
        let total = lines.len();
        let selected: Vec<&str> = match offset {
            None if limit > 0 => lines[total.saturating_sub(limit as usize)..].to_vec(),
            o => {
                let off = o.unwrap_or(0).max(0) as usize;
                lines
                    .iter()
                    .skip(off)
                    .take(limit.max(0) as usize)
                    .copied()
                    .collect()
            }
        };
        if s.exited() {
            self.consumed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(s.id.clone());
        }
        let mut m = Self::status_head(&s);
        m.insert("output".into(), selected.join("\n").into());
        m.insert("total_lines".into(), total.into());
        m.insert("showing".into(), format!("{} lines", selected.len()).into());
        Value::Object(m)
    }

    fn exit_snapshot(s: &Session, status: &str) -> Value {
        let mut m = Map::new();
        m.insert("status".into(), status.into());
        m.insert("command".into(), s.command.clone().into());
        m.extend(s.exit_fields());
        m.extend(s.completion_output());
        Value::Object(m)
    }

    /// `wait`: block until exit or timeout (`max_timeout` = TERMINAL_TIMEOUT).
    pub fn wait(&self, id: &str, timeout: Option<i64>, max_timeout: i64) -> Value {
        if let Some(t) = timeout.filter(|t| *t <= 0) {
            return json!({"status": "error", "error": format!("timeout must be positive (got {t})")});
        }
        let mut note = None;
        let mut effective = timeout.unwrap_or(max_timeout);
        if let Some(t) = timeout.filter(|t| *t > max_timeout) {
            effective = max_timeout;
            note = Some(format!(
                "Requested wait of {t}s was clamped to configured limit of {max_timeout}s"
            ));
        }
        let Some(s) = self.get(id) else {
            return not_found(id);
        };
        let deadline = Instant::now() + Duration::from_secs(effective.max(0) as u64);
        let mut g = s.state.lock().unwrap_or_else(|e| e.into_inner());
        while !g.published {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = s
                .done
                .wait_timeout(g, left.min(Duration::from_secs(1)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let exited = g.exited;
        let notify = g.notify_on_complete;
        drop(g);
        if exited {
            self.consumed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(s.id.clone());
            let mut r = Self::exit_snapshot(&s, "exited");
            if let Some(n) = note {
                r["timeout_note"] = n.into();
            }
            return r;
        }
        let mut base = format!(
            "Wait window of {effective}s elapsed — the process is still running. This is not an error."
        );
        base.push_str(&format!(
            " Uptime: {}s.",
            (hermes_core::now() - s.started_at) as i64
        ));
        base.push_str(if notify {
            " notify_on_complete is set: you will be notified on exit — do more work instead of waiting again."
        } else {
            " Poll again later or use terminal(background=true, notify_on_complete=true) next time for automatic notification."
        });
        json!({
            "status": "timeout", "command": s.command, "output": s.tail(1000), "process_running": true,
            "timeout_note": match note { Some(n) => format!("{n}. {base}"), None => base },
        })
    }

    fn signal_group(pid: u32, sig: &str) {
        // Windows: upstream's `_kill_process_windows`, already a forced tree kill.
        #[cfg(windows)]
        {
            let _ = sig;
            super::env::taskkill_tree(pid);
        }
        #[cfg(not(windows))]
        {
            let _ = Command::new("kill")
                .args([sig, &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = Command::new("kill")
                .args([sig, &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    /// `kill_process`.
    pub fn kill(&self, id: &str, source: &str) -> Value {
        let Some(s) = self.get(id) else {
            return not_found(id);
        };
        if s.exited() {
            return Self::exit_snapshot(&s, "already_exited");
        }
        if let Some(pid) = s.pid {
            Self::signal_group(pid, "-TERM");
            let deadline = Instant::now() + Duration::from_secs(3);
            while !s.exited() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !s.exited() {
                Self::signal_group(pid, "-KILL");
            }
        }
        if let Some(c) = s.child.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            c.kill();
        }
        let code = s
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exit_code
            .or(Some(-15));
        let arc = s.clone();
        self.finish(&arc, code, "killed", source);
        {
            let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.completion_reason != "killed" {
                st.completion_reason = "killed".into();
                st.termination_source = source.into();
            }
        }
        self.consumed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(s.id.clone());
        Self::exit_snapshot(&s, "killed")
    }

    fn stdin_op(
        &self,
        id: &str,
        f: impl FnOnce(&mut Option<Box<dyn Write + Send>>) -> Result<(), String>,
        ok: Value,
    ) -> Value {
        const NON_INTERACTIVE: &str =
            "Pass input non-interactively instead (arguments, a here-doc, or `printf ... | cmd`).";
        let Some(s) = self.get(id) else {
            return not_found(id);
        };
        // `_no_pty_reason`: a pty=true request that fell back says so instead of advising it again.
        let no_pty = (!s.pty_fallback.is_empty()).then(|| {
            format!(
                "pty=true was requested but {}, so it runs without stdin",
                s.pty_fallback
            )
        });
        if s.exited() {
            let msg = if !s.local || s.pty {
                "Process has already finished".to_owned()
            } else if let Some(reason) = &no_pty {
                format!(
                    "Process has already finished. It ran without stdin ({reason}), so if it read stdin, it got end-of-file at once. {NON_INTERACTIVE}"
                )
            } else {
                "Process has already finished. It was started without stdin (terminal background=true without pty=true), so if it read stdin, it got end-of-file at once. Relaunch it with terminal(background=true, pty=true) to send input.".to_owned()
            };
            return json!({"status": "already_exited", "error": msg});
        }
        let mut g = s.stdin.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            let msg = if !s.local {
                format!(
                    "Process stdin not available: it runs on a non-local terminal backend (or was recovered after a restart), which has no live stdin. {NON_INTERACTIVE}"
                )
            } else if s.pty {
                "Process stdin not available (stdin was closed)".to_owned()
            } else if let Some(reason) = &no_pty {
                format!(
                    "This process has no stdin: {reason}. Relaunching with pty=true would not help. {NON_INTERACTIVE}"
                )
            } else {
                "This process was started without stdin (terminal background=true without pty=true). Relaunch it with terminal(background=true, pty=true) to send input.".to_owned()
            };
            return json!({"status": "error", "error": msg});
        }
        match f(&mut g) {
            Ok(()) => ok,
            Err(e) => json!({"status": "error", "error": e}),
        }
    }

    pub fn write_stdin(&self, id: &str, data: &str) -> Value {
        let n = data.chars().count();
        self.stdin_op(
            id,
            |s| {
                s.as_mut().map_or(Ok(()), |s| {
                    s.write_all(data.as_bytes())
                        .and_then(|_| s.flush())
                        .map_err(|e| e.to_string())
                })
            },
            json!({"status": "ok", "bytes_written": n}),
        )
    }

    /// Data + Enter: the `\r` a keyboard sends on a PTY (`\r\n` on Windows: a bare `\n` never ends
    /// a ConPTY line read), `\n` on a pipe.
    pub fn submit_stdin(&self, id: &str, data: &str) -> Value {
        let enter = match self.get(id) {
            Some(s) if s.pty && cfg!(windows) => "\r\n",
            Some(s) if s.pty => "\r",
            _ => "\n",
        };
        self.write_stdin(id, &format!("{data}{enter}"))
    }

    pub fn close_stdin(&self, id: &str) -> Value {
        let pty = self.get(id).is_some_and(|s| s.pty);
        self.stdin_op(
            id,
            |s| {
                if pty {
                    // EOF (Ctrl-D) through the line discipline; twice ends a pending partial line.
                    s.as_mut().map_or(Ok(()), |s| {
                        s.write_all(b"\x04\x04")
                            .and_then(|_| s.flush())
                            .map_err(|e| e.to_string())
                    })
                } else {
                    *s = None;
                    Ok(())
                }
            },
            json!({"status": "ok", "message": if pty { "EOF sent" } else { "stdin closed" }}),
        )
    }

    /// `list_sessions`.
    pub fn list(&self, task_id: Option<&str>) -> Vec<Value> {
        let mut all: Vec<Arc<Session>> = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        all.extend(
            self.finished
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .cloned(),
        );
        all.sort_by(|a, b| {
            a.started_at
                .partial_cmp(&b.started_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        all.into_iter()
            .filter(|s| task_id.is_none_or(|t| s.task_id == t || s.owner_task_id == t))
            .map(|s| {
                let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut m = Map::new();
                m.insert("session_id".into(), s.id.clone().into());
                m.insert(
                    "command".into(),
                    s.command.chars().take(200).collect::<String>().into(),
                );
                m.insert("cwd".into(), s.cwd.clone().map_or(Value::Null, Value::from));
                m.insert("pid".into(), s.pid.map_or(Value::Null, Value::from));
                m.insert("owner_task_id".into(), s.owner_task_id.clone().into());
                m.insert(
                    "started_at".into(),
                    chrono::DateTime::<chrono::Local>::from(
                        UNIX_EPOCH + Duration::from_secs_f64(s.started_at),
                    )
                    .format("%Y-%m-%dT%H:%M:%S")
                    .to_string()
                    .into(),
                );
                m.insert(
                    "uptime_seconds".into(),
                    ((hermes_core::now() - s.started_at) as i64).into(),
                );
                m.insert(
                    "status".into(),
                    if st.exited { "exited" } else { "running" }.into(),
                );
                m.insert("output_preview".into(), tail_chars(&st.output, 200).into());
                if !st.watch_patterns.is_empty() && !st.watch_disabled {
                    m.insert("watch_patterns".into(), st.watch_patterns.clone().into());
                    m.insert("watch_hit".into(), (st.watch_hits > 0).into());
                }
                if st.notify_on_complete {
                    m.insert("notify_on_complete".into(), true.into());
                }
                if s.persist_on_release {
                    m.insert("persist_on_release".into(), true.into());
                }
                if st.exited {
                    m.insert(
                        "exit_code".into(),
                        st.exit_code.map_or(Value::Null, Value::from),
                    );
                    m.insert("exited_at".into(), st.exited_at.into());
                    m.insert(
                        "completion_reason".into(),
                        st.completion_reason.clone().into(),
                    );
                }
                Value::Object(m)
            })
            .collect()
    }

    /// Hand a running process to another owner (`process_manage handoff`).
    pub fn transfer(&self, id: &str, note: &str) -> bool {
        match self.get(id) {
            Some(s) if !s.exited() => {
                let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
                st.handoff_note = note.to_owned();
                st.notify_on_complete = true;
                true
            }
            _ => false,
        }
    }

    fn prune(&self) {
        let mut f = self.finished.lock().unwrap_or_else(|e| e.into_inner());
        let t = hermes_core::now();
        f.retain(|s| {
            t - s.state.lock().unwrap_or_else(|e| e.into_inner()).exited_at < FINISHED_TTL_SECONDS
        });
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner()).len();
        while f.len() + running >= MAX_PROCESSES && !f.is_empty() {
            f.remove(0);
        }
    }

    /// Completion receipt (`save_completed_result`) under `logs/process-results/`.
    fn save_result(&self, s: &Session) {
        let Some(home) = self.home() else { return };
        let dir = home.join("logs").join("process-results");
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
        let rec = json!({
            "id": s.id, "command": redact_sensitive_text(&s.command, Redact { code_file: true, force: true, ..Default::default() }),
            "cwd": s.cwd, "task_id": s.task_id, "owner_task_id": s.owner_task_id, "session_key": s.session_key,
            "parent_session_id": s.parent_session_id, "started_at": s.started_at, "exit_code": st.exit_code,
            "completion_reason": st.completion_reason, "termination_source": st.termination_source,
            "notify_on_complete": st.notify_on_complete,
            "output": redact_sensitive_text(&st.output, Redact { force: true, code_file: true, ..Default::default() }),
        });
        drop(st);
        let _ = hermes_core::fsutil::atomic_write(
            &dir.join(format!("{}.json", s.id)),
            json_indent2(&rec).as_bytes(),
            hermes_core::fsutil::Mode::Force(0o600),
        );
        // Prune: 7 days, newest 64.
        let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("proc_"))
                    .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                    .collect()
            })
            .unwrap_or_default();
        let cutoff = SystemTime::now() - Duration::from_secs_f64(RESULT_RETENTION_SECONDS);
        files.retain(|(m, p)| {
            if *m < cutoff {
                let _ = std::fs::remove_file(p);
                false
            } else {
                true
            }
        });
        files.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        for (_, p) in files.iter().skip(MAX_RETAINED_RESULTS) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// `processes.json` crash checkpoint (upstream field set and order).
    fn write_checkpoint(&self) {
        let Some(home) = self.home() else { return };
        let entries: Vec<Value> = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|s| !s.exited())
            .map(|s| {
                let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
                json!({
                    "session_id": s.id,
                    "command": redact_sensitive_text(&s.command, Redact { code_file: true, ..Default::default() }),
                    "pid": s.pid, "pid_scope": "host", "host_start_time": Value::Null, "systemd_unit": "",
                    "wsl_chain": false, "cwd": s.cwd, "started_at": s.started_at, "task_id": s.task_id,
                    "owner_task_id": s.owner_task_id, "session_key": s.session_key,
                    "watcher_platform": "", "watcher_chat_id": "", "watcher_user_id": "", "watcher_user_name": "",
                    "watcher_thread_id": "", "watcher_message_id": "", "watcher_interval": 0,
                    "parent_session_id": s.parent_session_id, "notify_on_complete": st.notify_on_complete,
                    "completion_output_chars": st.completion_output_chars, "watch_patterns": st.watch_patterns,
                    "heartbeat_seconds": st.heartbeat_seconds, "persist_on_release": s.persist_on_release,
                    "output_log": "", "owner_pid": std::process::id(),
                })
            })
            .collect();
        let path = home.join("processes.json");
        let lock = home.join("processes.json.lock");
        if let Ok(_g) = hermes_core::fsutil::lock_exclusive(
            &lock,
            Duration::from_secs(5),
            "processes.json lock timeout",
        ) {
            // Keep other interpreters' entries whose pid is not ours to track.
            let mut all = entries;
            let known: Vec<String> = all
                .iter()
                .filter_map(|e| e["session_id"].as_str().map(str::to_owned))
                .collect();
            if let Ok(prev) = std::fs::read_to_string(&path)
                .map(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')))
            {
                for e in prev
                    .ok()
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default()
                {
                    let foreign = e
                        .get("owner_pid")
                        .and_then(Value::as_u64)
                        .is_some_and(|p| p != u64::from(std::process::id()));
                    if foreign
                        && !e["session_id"]
                            .as_str()
                            .is_some_and(|id| known.iter().any(|k| k == id))
                    {
                        all.push(e);
                    }
                }
            }
            let _ = hermes_core::fsutil::atomic_write(
                &path,
                json_indent2(&Value::Array(all)).as_bytes(),
                hermes_core::fsutil::Mode::PreserveOr(0o644),
            );
        }
    }
}

fn global_event(t: &str, message: &str, suppressed: Option<u32>) -> Value {
    let mut m = Map::new();
    m.insert("session_id".into(), "".into());
    m.insert("session_key".into(), "".into());
    m.insert("command".into(), "".into());
    m.insert("type".into(), t.into());
    if let Some(s) = suppressed {
        m.insert("suppressed".into(), s.into());
    }
    m.insert("message".into(), message.into());
    for k in ["platform", "chat_id", "user_id", "user_name", "thread_id"] {
        m.insert(k.into(), "".into());
    }
    Value::Object(m)
}

#[cfg(unix)]
fn exit_code_of(s: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    s.code().unwrap_or_else(|| -s.signal().unwrap_or(0))
}

#[cfg(not(unix))]
fn exit_code_of(s: std::process::ExitStatus) -> i32 {
    s.code().unwrap_or(-1)
}

/// `json.dump(indent=2, ensure_ascii=False)`.
pub fn json_indent2(v: &Value) -> String {
    pyjson::dumps(v, pyjson::Style::UNICODE.indent(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_with(reg: &Arc<ProcessRegistry>, cmd: &str, home: &Path, pty: bool) -> Arc<Session> {
        reg.spawn(Spawn {
            command: cmd,
            cwd: None,
            task_id: "t",
            owner_task_id: "t",
            session_key: "",
            parent_session_id: "",
            persist_on_release: false,
            pty,
            env: std::env::vars().collect(),
            exec_prefix: vec![],
            home,
        })
        .unwrap()
    }

    fn spawn(reg: &Arc<ProcessRegistry>, cmd: &str, home: &Path) -> Arc<Session> {
        spawn_with(reg, cmd, home, false)
    }

    #[test]
    fn spawn_wait_receipt_and_notification() {
        let d = tempfile::tempdir().unwrap();
        let reg = Arc::new(ProcessRegistry::default());
        let s = spawn(&reg, "echo hello; exit 3", d.path());
        s.set_notify(true, 0);
        let r = reg.wait(&s.id, Some(10), 180);
        assert_eq!(r["status"], "exited");
        assert_eq!(r["exit_code"], 3);
        assert_eq!(r["output"], "hello\n");
        assert!(
            d.path()
                .join("logs/process-results")
                .join(format!("{}.json", s.id))
                .exists()
        );
        let ev = reg.drain_notifications(None);
        assert!(ev.is_empty(), "wait consumed the completion");
        assert_eq!(reg.poll(&s.id[..8], false)["status"], "not_found");
        assert_eq!(
            reg.resolve(&s.id[5..9]).map(|x| x.id.clone()),
            Some(s.id.clone())
        );
    }

    #[test]
    fn stdin_kill_and_timeout() {
        let d = tempfile::tempdir().unwrap();
        let reg = Arc::new(ProcessRegistry::default());
        let piped = spawn(&reg, "sleep 5", d.path());
        assert!(
            reg.write_stdin(&piped.id, "x")["error"]
                .as_str()
                .unwrap()
                .starts_with("This process was started without stdin")
        );
        reg.kill(&piped.id, "process.kill");
        let s = spawn_with(&reg, "read x; echo got:$x; sleep 30", d.path(), true);
        assert_eq!(reg.submit_stdin(&s.id, "abc")["status"], "ok");
        let r = reg.wait(&s.id, Some(1), 180);
        assert_eq!(r["status"], "timeout");
        assert_eq!(r["process_running"], true);
        assert!(
            r["timeout_note"]
                .as_str()
                .unwrap()
                .starts_with("Wait window of 1s elapsed")
        );
        let k = reg.kill(&s.id, "process.kill");
        assert_eq!(k["status"], "killed");
        assert!(k["output"].as_str().unwrap().contains("got:abc"));
        assert_eq!(
            reg.wait(&s.id, Some(0), 180)["error"],
            "timeout must be positive (got 0)"
        );
    }

    #[test]
    fn watch_pattern_events_and_rate_limit() {
        let d = tempfile::tempdir().unwrap();
        let reg = Arc::new(ProcessRegistry::default());
        // Alive while the matches are fed: an exited session ignores watch patterns.
        let s = spawn(&reg, "echo READY; echo READY again; sleep 2", d.path());
        s.set_watch_patterns(vec!["READY".into()]);
        // The first chunk may already have been read before the patterns were set: feed directly.
        reg.check_watch_patterns(&s, "x READY\n");
        reg.check_watch_patterns(&s, "y READY\n");
        let ev = reg.drain_notifications(None);
        let matches: Vec<&Value> = ev.iter().filter(|e| e["type"] == "watch_match").collect();
        assert_eq!(
            matches.len(),
            1,
            "second match inside the 15s cooldown is suppressed"
        );
        assert_eq!(matches[0]["pattern"], "READY");
        reg.wait(&s.id, Some(5), 180);
    }

    #[test]
    fn indent2_matches_python() {
        assert_eq!(
            json_indent2(&json!({"a": [1, {"b": "é"}], "c": {}})),
            "{\n  \"a\": [\n    1,\n    {\n      \"b\": \"é\"\n    }\n  ],\n  \"c\": {}\n}"
        );
    }
}
