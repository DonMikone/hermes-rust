//! `terminal` tool (`tools/terminal_tool.py`, `terminal_tool_background.py`,
//! `terminal_tool_result.py`): foreground execution on the local or Docker backend, tracked
//! background processes, approval guards, output truncation/redaction and hints.

#[cfg(windows)]
mod conpty;
pub mod env;
pub mod guards;
pub mod process;
pub mod process_tool;

use std::path::Path;
use std::sync::LazyLock;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::registry::tool_error;
use crate::spec::{ToolCtx, ToolResult};
use env::{Backend, ExecRequest, TermConfig};
use hermes_core::pyjson;

pub const FOREGROUND_MAX_TIMEOUT: i64 = 600;

static ANSI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\][\s\S]*?(?:\x07|\x1b\\)|[PX^_][\s\S]*?\x1b\\|[\x20-\x2f]+[\x30-\x7e]|[\x30-\x7e])|\x{9b}[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x{9d}[\s\S]*?(?:\x07|\x{9c})")
        .unwrap()
});

/// `utils.text.strip_ansi`.
pub fn strip_ansi(text: &str) -> String {
    if !text
        .chars()
        .any(|c| c == '\x1b' || ('\u{80}'..='\u{9f}').contains(&c))
    {
        return text.to_owned();
    }
    ANSI_RE.replace_all(text, "").into_owned()
}

/// POSIX single-quote a word for the shell (`shlex.quote`).
pub fn shell_quote(s: &str) -> String {
    crate::approval::detection::shlex::quote(s)
}

/// `_error_json`.
fn error_json(
    error: &str,
    exit_code: i64,
    status: Option<&str>,
    extra: Map<String, Value>,
) -> String {
    let mut m = Map::new();
    m.insert("output".into(), "".into());
    m.insert("exit_code".into(), exit_code.into());
    m.insert("error".into(), error.into());
    if let Some(s) = status {
        m.insert("status".into(), s.into());
    }
    m.extend(extra);
    pyjson::dumps(&Value::Object(m), pyjson::Style::UNICODE)
}

fn blocked_json(error: &str, status: &str) -> String {
    pyjson::dumps(
        &json!({"output": "", "exit_code": 1, "error": error, "status": status}),
        pyjson::Style::UNICODE,
    )
}

fn redact_error_text(ctx: &ToolCtx, s: &str) -> String {
    guards::redact_terminal_output(s, "", &ctx.home, true)
}

/// `check_terminal_requirements`.
pub fn check(ctx: &ToolCtx) -> bool {
    match TermConfig::resolve(ctx) {
        Ok(c) => match c.env_type.as_str() {
            "local" => true,
            "docker" => env::find_docker().is_some(),
            _ => false,
        },
        Err(_) => false,
    }
}

const PTY_DISABLED_REASON: &str = "PTY disabled for this command because it expects piped stdin/EOF (for example gh auth login --with-token). For local background processes, call process_manage(action='close') after writing so it receives EOF.";
const SILENT_BACKGROUND_HINT: &str = "background=true without notify_on_complete=true means this process runs SILENTLY — you will not be told when it exits. If this is a bounded task (test suite, build, CI poller, deploy, anything with a defined end), you almost certainly wanted notify_on_complete=true so the system pings you on exit. Re-launch with notify_on_complete=true, or call process_manage(action='poll') / process_manage(action='wait') yourself to learn the outcome. Only ignore this hint for genuine long-lived processes that never exit (servers, watchers, daemons).";
const HOMEBREW_CI_POLLER_HINT: &str = "This looks like a homebrewed CI poller built from `gh pr view --json statusCheckRollup` and/or `gh pr checks | jq`. That shape has burned us repeatedly in hermes-agent dev work (PRs #31329, #31448, #31695, #31709, #31745, #32264, #33131) — stdout buffering kills output capture, jq null-key edge cases silently exit the loop, conclusion-vs-status field confusion exits early with bogus all-green verdicts, TTY-only summary banners never appear when piped. Use the canonical snippets in the green-ci-policy skill instead: the exit-code-driven `gh pr checks $PR >/dev/null` (rc 0 = green, 8 = pending, else fail) for exit-on-first-fail behavior, or the column-2 awk-on-tabs poller (`awk -F\"\\t\" \"$2==\\\"pending\\\"\"`) for sharded matrices. Load skill_view(name='github/hermes-agent-dev', file_path='references/green-ci-policy.md') for the verbatim snippets. If you must roll a custom loop with rich structured output, write each tick to a known file (`tee -a $TMPDIR/ci.log`) and rely on `process_manage(action='log')` to read THAT file — do not rely on background-process stdout capture for line-buffered shell loops.";
const AUTO_BACKGROUND_NOTE: &str = "Ran in the background (the trailing & was converted to background=true; Hermes tracks the process). Do NOT re-run it. Use process_manage (poll/log/wait/kill, session_id above) to check it.";
const ASYNC_UNSUPPORTED_NOTE: &str = "notify_on_complete / watch_patterns are not available in this session — it cannot receive an async completion after the turn ends (a one-shot runner such as `hermes -z`, a /bg background task, a cron job, a Kanban worker, a hosted agent, or a stateless HTTP endpoint). The process is running in the background; retrieve its result with process_manage(action='poll') or process_manage(action='wait').";
const SUBAGENT_NOTIFY_NOTE: &str = "You are a subagent: this process's completion notice will NOT reach your parent, and the process is killed when you finish. Before you finish, either wait for it (process_manage wait), kill it, or hand it to your parent with process_manage(action='handoff', session_id=..., data='<purpose>') so the parent receives its completion. For CI watchers prefer returning the fact (PR number, SHA) and letting the parent watch.";
const PROMOTED_NOTE: &str = "Requested foreground timeout {requested}s exceeds the {cap}s cap, so this command was started as a tracked background process with notify_on_complete=true instead of being refused. Do NOT re-run it. Its completion (exit code + output tail) arrives as a notification; poll with process_manage(action=\"poll\", session_id=...) if you need it sooner.";
const PROMOTED_NOTE_POLL_ONLY: &str = "Requested foreground timeout {requested}s exceeds the {cap}s cap, so this command was started as a tracked background process instead of being refused. Do NOT re-run it. This session cannot receive completion notifications, so poll it with process_manage(action=\"poll\", session_id=...) until it exits.";
const LIFECYCLE_BLOCK: &str = "Blocked: command or referenced script cannot restart, stop, or uninstall the gateway from inside the gateway process. The gateway would kill this command before it could complete (SIGTERM propagates to child processes). Run `hermes gateway restart` from a separate shell outside the running gateway.";
const HOST_INTERPRETER_KILL_REJECTION: &str = "Blocked: this command kills every process whose image/name matches the Python interpreter, which is the process hosting this gateway (and this command). Stop only the process you own instead: process(action=\"kill\", session_id=\"proc_…\") for a background job Hermes started, or kill/taskkill by its explicit PID.";

/// Sessions that can receive an async completion after the turn (`async_delivery_supported`).
fn async_delivery_supported(ctx: &ToolCtx) -> bool {
    ctx.unattended.is_none()
        && !matches!(ctx.platform.as_str(), "api_server" | "cron")
        && !ctx.background_review
}

/// The `terminal` handler (`_handle_terminal`).
pub fn handle(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    Box::pin(async move { Ok(handle_inner(ctx, args).await) })
}

async fn handle_inner(ctx: ToolCtx, args: Value) -> String {
    let a = args.as_object().cloned().unwrap_or_default();
    if !a.contains_key("command") && a.contains_key("code") {
        return tool_error(
            "terminal received a 'code' parameter, but it requires a shell command in 'command'. Use execute_code(code=...) for Python; for shell, retry as terminal(command=...).",
        );
    }
    let notify = a.get("notify").filter(|v| !v.is_null());
    let mut notify_on_complete = a
        .get("notify_on_complete")
        .is_some_and(hermes_core::config::truthy);
    let mut watch_patterns: Option<Vec<String>> = a
        .get("watch_patterns")
        .and_then(Value::as_array)
        .map(|l| l.iter().map(pyjson::py_str).collect());
    let hb_raw = a
        .get("heartbeat")
        .filter(|v| hermes_core::config::truthy(v));
    let mut heartbeat = match hb_raw {
        None => 0,
        Some(Value::Number(n)) if n.is_i64() && n.as_i64().unwrap_or(-1) >= 0 => {
            n.as_i64().unwrap_or(0) as u64
        }
        Some(_) => {
            return tool_error(
                "heartbeat must be a whole number of seconds (0 disables; positive values are clamped to min 60).",
            );
        }
    };
    let persist = a
        .get("persist_on_release")
        .is_some_and(hermes_core::config::truthy);
    let background = a.get("background").is_some_and(hermes_core::config::truthy);
    let pty = a.get("pty").is_some_and(hermes_core::config::truthy);
    if !background {
        if notify.is_some_and(hermes_core::config::truthy)
            || watch_patterns.as_ref().is_some_and(|w| !w.is_empty())
            || notify_on_complete
        {
            return tool_error(
                "notify only applies to background commands (foreground results return directly). Either drop it, or run as terminal(command=..., background=true, notify=...).",
            );
        }
        heartbeat = 0;
        if pty {
            return tool_error(
                "pty requires background=true (a PTY session is interacted with via process_manage(action='write'/'submit'), which needs a tracked background process). Retry as terminal(command=..., background=true, pty=true).",
            );
        }
        if persist {
            return tool_error(
                "persist_on_release only applies to background commands (a foreground process is awaited inline and has nothing to persist). Retry as terminal(command=..., background=true, persist_on_release=true).",
            );
        }
    }
    match notify {
        None => {}
        Some(Value::Bool(b)) => {
            notify_on_complete = *b;
            watch_patterns = None;
        }
        Some(Value::Array(l)) => {
            watch_patterns = Some(l.iter().map(pyjson::py_str).collect());
            notify_on_complete = false;
        }
        Some(_) => {
            return tool_error(
                "notify must be true/false (notify on exit) or a list of strings (notify on output pattern match).",
            );
        }
    }
    if heartbeat > 0 {
        notify_on_complete = true;
    }
    let call = Call {
        background,
        timeout: a
            .get("timeout")
            .filter(|v| !v.is_null())
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))),
        workdir: a
            .get("workdir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        pty,
        notify_on_complete,
        watch_patterns: watch_patterns.filter(|w| !w.is_empty()),
        heartbeat,
        persist,
        force: false,
    };
    terminal_tool(&ctx, a.get("command").cloned().unwrap_or(Value::Null), call).await
}

/// One terminal call's parameters (`terminal_tool` kwargs).
#[derive(Debug, Clone, Default)]
pub struct Call {
    pub background: bool,
    pub timeout: Option<i64>,
    pub workdir: Option<String>,
    pub pty: bool,
    pub notify_on_complete: bool,
    pub watch_patterns: Option<Vec<String>>,
    pub heartbeat: u64,
    pub persist: bool,
    /// Caller already vetted the command (skips approval layers, not the floor).
    pub force: bool,
}

fn is_container(env_type: &str) -> bool {
    env_type != "local"
}

/// `_resolve_command_cwd`.
fn resolve_command_cwd(
    ctx: &ToolCtx,
    workdir: Option<&str>,
    default_cwd: &str,
    env_type: &str,
    mounted_host: Option<&str>,
) -> String {
    if let Some(w) = workdir {
        if let (true, Some(h)) = (is_container(env_type), mounted_host)
            && let Some(rest) = w.strip_prefix(h)
        {
            return format!("/workspace{rest}");
        }
        return w.to_owned();
    }
    let recorded = ctx
        .state
        .session_cwd(&ctx.task_id)
        .map(|p| p.to_string_lossy().into_owned());
    match recorded {
        Some(r)
            if is_container(env_type)
                && (r.starts_with("/Users/") || r.starts_with("/home/") || !r.starts_with('/')) =>
        {
            match mounted_host.and_then(|h| r.strip_prefix(h)) {
                Some(rest) => format!("/workspace{rest}"),
                None => default_cwd.to_owned(),
            }
        }
        Some(r) => r,
        None => default_cwd.to_owned(),
    }
}

/// `terminal_tool`.
pub async fn terminal_tool(ctx: &ToolCtx, command: Value, mut call: Call) -> String {
    let Value::String(mut command) = command else {
        return error_json(
            &format!(
                "Invalid command: expected string, got {}",
                pyjson::py_type_name(&command)
            ),
            -1,
            Some("error"),
            Map::new(),
        );
    };
    let cfg = match TermConfig::resolve(ctx) {
        Ok(c) => c,
        Err(e) => return fatal_error(ctx, &e),
    };
    if !matches!(cfg.env_type.as_str(), "local" | "docker") {
        return fatal_error(
            ctx,
            &format!(
                "Unknown or unsupported terminal backend '{}' in hermes-rs (supported: local, docker)",
                cfg.env_type
            ),
        );
    }
    if let Some(t) = call.timeout.filter(|t| *t <= 0) {
        return tool_error(&format!(
            "timeout must be a positive number of seconds (got {t})."
        ));
    }
    let mut promoted = None;
    let mut auto_bg = false;
    if !call.background {
        match guards::trailing_amp_background_command(&command) {
            Some(stripped) => {
                command = stripped;
                call.background = true;
                auto_bg = true;
            }
            None => {
                if let Some(g) = guards::foreground_background_guidance(&command) {
                    return error_json(g, -1, Some("error"), Map::new());
                }
                if let Some(t) = call.timeout.filter(|t| *t > FOREGROUND_MAX_TIMEOUT) {
                    promoted = Some(t);
                }
            }
        }
    }
    let effective_timeout = call.timeout.map_or(cfg.timeout, |t| t as u64);
    // Session cwd: recorded > config.
    let plan_cwd = ctx
        .state
        .session_cwd(&ctx.task_id)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| cfg.cwd.clone());
    let container_key = "default".to_owned();
    let backend = {
        let (c, cfg2, key) = (ctx.clone(), cfg.clone(), container_key.clone());
        match tokio::task::spawn_blocking(move || c.state.terminals.acquire(&c, &cfg2, &key)).await
        {
            Ok(Ok(b)) => b,
            Ok(Err(d)) => return degraded(ctx, &cfg, d, &container_key),
            Err(e) => return fatal_error(ctx, &e.to_string()),
        }
    };
    let env_type = backend.env_type();
    // Pre-exec blocks.
    if ctx.gateway_session {
        use crate::approval::detection::lifecycle::{
            contains_gateway_lifecycle_command, contains_host_interpreter_kill,
        };
        if contains_gateway_lifecycle_command(&command) {
            return blocked_json(
                if contains_host_interpreter_kill(&command) {
                    HOST_INTERPRETER_KILL_REJECTION
                } else {
                    LIFECYCLE_BLOCK
                },
                "error",
            );
        }
    }
    if let Some(w) = &call.workdir {
        if let Some(e) = guards::validate_workdir(w) {
            return error_json(&e, -1, Some("blocked"), Map::new());
        }
        if env_type == "local" && !Path::new(w).is_dir() {
            return error_json(
                &format!(
                    "workdir {w} does not exist or is not accessible; the command did not run. Create it first or pass an existing directory."
                ),
                126,
                Some("error"),
                Map::new(),
            );
        }
    }
    // Approval guards.
    let has_host_access = cfg.has_host_access();
    let approval = if call.force {
        crate::approval::check_preconfirmed_command_guards(ctx, &command, env_type, has_host_access)
            .await
    } else {
        crate::approval::check_all_command_guards(ctx, &command, env_type, has_host_access).await
    };
    let s = |k: &str| approval.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut approval_note: Option<String> = None;
    if approval.get("approved") != Some(&Value::Bool(true)) {
        if s("status").as_deref() == Some("pending_approval") {
            let mut extra = Map::new();
            extra.insert("approval_pending".into(), true.into());
            extra.insert(
                "command".into(),
                s("command").unwrap_or_else(|| command.clone()).into(),
            );
            extra.insert(
                "description".into(),
                s("description")
                    .unwrap_or_else(|| "command flagged".into())
                    .into(),
            );
            extra.insert(
                "pattern_key".into(),
                s("pattern_key").unwrap_or_default().into(),
            );
            extra.insert(
                "smart_denied".into(),
                approval
                    .get("smart_denied")
                    .cloned()
                    .unwrap_or(false.into()),
            );
            extra.insert(
                "allow_permanent".into(),
                approval
                    .get("allow_permanent")
                    .cloned()
                    .unwrap_or(true.into()),
            );
            return error_json("", -1, Some("pending_approval"), extra);
        }
        let desc = s("description").unwrap_or_else(|| "command flagged".into());
        let msg = s("message").unwrap_or_else(|| format!("Command denied: {desc}. Use the approval prompt to allow it, or rephrase the command."));
        let mut extra = Map::new();
        if let Some(u) = s("user_summary").filter(|u| !u.is_empty()) {
            extra.insert("user_summary".into(), u.into());
        }
        return error_json(&msg, -1, Some("blocked"), extra);
    } else if !call.force {
        let desc = s("description").unwrap_or_else(|| "flagged as dangerous".into());
        if approval
            .get("user_approved")
            .is_some_and(hermes_core::config::truthy)
        {
            approval_note = Some(format!(
                "Command required approval ({desc}) and was approved by the user."
            ));
        } else if approval
            .get("smart_approved")
            .is_some_and(hermes_core::config::truthy)
        {
            approval_note = Some(format!(
                "Command was flagged ({desc}) and auto-approved by smart approval."
            ));
        } else if let Some(p) = s("pre_approved_note") {
            approval_note = Some(p);
        }
    }
    let pty_disabled = call.pty && guards::command_requires_pipe_stdin(&command);
    if promoted.is_some() {
        call.background = true;
        call.notify_on_complete = true;
        call.watch_patterns = None;
    }
    if call.background {
        let r = spawn_background(
            ctx,
            &backend,
            &command,
            &plan_cwd,
            &call,
            approval_note.as_deref(),
            pty_disabled,
            auto_bg && promoted.is_none(),
        );
        return match promoted {
            Some(req) => with_promoted_note(r, req),
            None => r,
        };
    }
    run_foreground(
        ctx,
        &backend,
        &cfg,
        &command,
        &plan_cwd,
        &call,
        effective_timeout,
        approval_note,
    )
    .await
}

fn fatal_error(ctx: &ToolCtx, e: &str) -> String {
    pyjson::dumps(
        &json!({"output": "", "exit_code": -1, "error": redact_error_text(ctx, &format!("Failed to execute command: {e}")), "status": "error"}),
        pyjson::Style::UNICODE,
    )
}

fn degraded(ctx: &ToolCtx, cfg: &TermConfig, d: env::Degraded, key: &str) -> String {
    if cfg.degraded_mode == "fail" {
        return fatal_error(ctx, &d.reason);
    }
    ctx.state.terminals.evict(key);
    pyjson::dumps(
        &json!({
            "output": "", "exit_code": -1, "status": "degraded", "reason": d.reason, "retry_hint": d.retry_hint,
            "error": format!("Terminal backend degraded: {}", d.reason),
        }),
        pyjson::Style::UNICODE,
    )
}

fn with_promoted_note(result: String, requested: i64) -> String {
    let Ok(Value::Object(mut m)) = serde_json::from_str::<Value>(&result) else {
        return result;
    };
    if m.get("error").is_some_and(hermes_core::config::truthy) {
        return result;
    }
    let t = if m
        .get("notify_on_complete")
        .is_some_and(hermes_core::config::truthy)
    {
        PROMOTED_NOTE
    } else {
        PROMOTED_NOTE_POLL_ONLY
    };
    m.insert(
        "promoted_from_foreground".into(),
        t.replace("{requested}", &requested.to_string())
            .replace("{cap}", &FOREGROUND_MAX_TIMEOUT.to_string())
            .into(),
    );
    pyjson::dumps(&Value::Object(m), pyjson::Style::UNICODE)
}

#[allow(clippy::too_many_arguments)]
fn spawn_background(
    ctx: &ToolCtx,
    backend: &Backend,
    command: &str,
    plan_cwd: &str,
    call: &Call,
    approval_note: Option<&str>,
    pty_disabled: bool,
    auto_backgrounded: bool,
) -> String {
    let cwd = resolve_command_cwd(
        ctx,
        call.workdir.as_deref(),
        plan_cwd,
        backend.env_type(),
        backend.host_cwd(),
    );
    let (exec_prefix, env, use_pty) = match backend {
        Backend::Local => (vec![], env::local_child_env(ctx), call.pty && !pty_disabled),
        Backend::Docker(d) => (d.exec_prefix(true), vec![], false),
    };
    let local_cwd = match backend {
        Backend::Local if !Path::new(&cwd).is_dir() => None,
        _ => Some(cwd.as_str()),
    };
    let spawned = ctx.state.processes.spawn(process::Spawn {
        command,
        cwd: local_cwd,
        task_id: &ctx.task_id,
        owner_task_id: &ctx.task_id,
        session_key: &ctx.session_id,
        parent_session_id: &ctx.session_id,
        persist_on_release: call.persist,
        pty: use_pty,
        env,
        exec_prefix,
        home: &ctx.home,
    });
    let s = match spawned {
        Ok(s) => s,
        Err(e) => {
            return pyjson::dumps(
                &json!({"output": "", "exit_code": -1, "error": redact_error_text(ctx, &format!("Failed to start background process: {e}"))}),
                pyjson::Style::UNICODE,
            );
        }
    };
    let mut r = Map::new();
    r.insert("output".into(), "Background process started".into());
    r.insert("session_id".into(), s.id.clone().into());
    r.insert("pid".into(), s.pid.map_or(Value::Null, Value::from));
    r.insert("exit_code".into(), 0.into());
    r.insert("error".into(), Value::Null);
    if call.persist {
        r.insert("persist_on_release".into(), true.into());
    }
    if local_cwd.is_none() && matches!(backend, Backend::Local) {
        let used = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".into());
        r.insert(
            "cwd_fallback".into(),
            guards::cwd_fallback_note(&cwd, &used).into(),
        );
    }
    if let Some(n) = approval_note {
        r.insert("approval".into(), n.into());
    }
    if pty_disabled {
        r.insert("pty_note".into(), PTY_DISABLED_REASON.into());
    }
    if auto_backgrounded {
        r.insert("auto_backgrounded".into(), AUTO_BACKGROUND_NOTE.into());
    } else if !call.notify_on_complete && call.watch_patterns.is_none() {
        r.insert("hint".into(), SILENT_BACKGROUND_HINT.into());
    }
    let has_gh = command.contains("gh pr view") || command.contains("gh pr checks");
    let has_jq = command.contains(" jq ") || command.contains("| jq") || command.contains("$(jq");
    if command.contains("statusCheckRollup") || (has_gh && has_jq) {
        let h = match r.get("hint").and_then(Value::as_str) {
            Some(e) => format!("{e}\n\n{HOMEBREW_CI_POLLER_HINT}"),
            None => HOMEBREW_CI_POLLER_HINT.to_owned(),
        };
        r.insert("hint".into(), h.into());
    }
    let (mut notify, mut watch) = (call.notify_on_complete, call.watch_patterns.clone());
    if (notify || watch.is_some()) && !async_delivery_supported(ctx) {
        r.insert("notify_on_complete".into(), false.into());
        r.insert("notify_unsupported".into(), ASYNC_UNSUPPORTED_NOTE.into());
        notify = false;
        watch = None;
    }
    if notify && watch.is_some() {
        r.insert("watch_patterns_ignored".into(), "watch_patterns ignored because notify_on_complete=True; these two flags produce duplicate notifications when combined".into());
        watch = None;
    }
    if notify {
        s.set_notify(true, 0);
        r.insert("notify_on_complete".into(), true.into());
        if ctx.delegate_depth > 0 {
            r.insert("notify_on_complete".into(), false.into());
            r.insert("subagent_note".into(), SUBAGENT_NOTIFY_NOTE.into());
        } else if call.heartbeat > 0 {
            r.insert(
                "heartbeat_seconds".into(),
                ctx.state.processes.arm_heartbeat(&s, call.heartbeat).into(),
            );
        }
    } else if call.heartbeat > 0 {
        r.insert(
            "heartbeat_ignored".into(),
            "heartbeat needs notify=true delivery, which this session cannot receive".into(),
        );
    }
    if let Some(w) = watch {
        s.set_watch_patterns(w.clone());
        r.insert("watch_patterns".into(), w.into());
    }
    pyjson::dumps(&Value::Object(r), pyjson::Style::UNICODE)
}

#[allow(clippy::too_many_arguments)]
async fn run_foreground(
    ctx: &ToolCtx,
    backend: &Backend,
    cfg: &TermConfig,
    command: &str,
    plan_cwd: &str,
    call: &Call,
    timeout: u64,
    approval_note: Option<String>,
) -> String {
    let command_cwd = resolve_command_cwd(
        ctx,
        call.workdir.as_deref(),
        plan_cwd,
        backend.env_type(),
        backend.host_cwd(),
    );
    // Sudo: rewrite to `sudo -S -p ''` and pipe SUDO_PASSWORD when configured.
    let (mut run_cmd, mut stdin) = (command.to_owned(), None);
    let (rewritten, n) = guards::rewrite_sudo(command);
    if n > 0
        && let Some(pw) = hermes_core::config::get_env_value(&ctx.home, "SUDO_PASSWORD")
    {
        run_cmd = rewritten;
        stdin = Some(format!("{pw}\n").repeat(n));
    }
    let persistent = match backend {
        Backend::Local => cfg.local_persistent,
        Backend::Docker(_) => true,
    };
    let (c, b, cwd2, task) = (
        ctx.clone(),
        backend.clone(),
        command_cwd.clone(),
        ctx.task_id.clone(),
    );
    let allow_fb = call.workdir.is_none();
    let res = tokio::task::spawn_blocking(move || {
        env::execute(
            &c,
            &b,
            &ExecRequest {
                command: &run_cmd,
                cwd: &cwd2,
                timeout,
                allow_cwd_fallback: allow_fb,
                stdin,
                task_key: &task,
                persistent,
            },
        )
    })
    .await;
    let result = match res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => {
            return error_json(
                &format!("Command timed out after {timeout} seconds"),
                124,
                None,
                Map::new(),
            );
        }
        Ok(Err(e)) => {
            return error_json(
                &redact_error_text(ctx, &format!("Command execution failed: OSError: {e}")),
                -1,
                None,
                Map::new(),
            );
        }
        Err(e) => return fatal_error(ctx, &e.to_string()),
    };
    finalize(
        ctx,
        command,
        result,
        call.workdir.as_deref(),
        &command_cwd,
        approval_note,
    )
}

/// `finalize_foreground_result`.
fn finalize(
    ctx: &ToolCtx,
    command: &str,
    result: env::ExecResult,
    workdir: Option<&str>,
    command_cwd: &str,
    mut approval_note: Option<String>,
) -> String {
    if let (None, Some(c)) = (workdir, &result.cwd) {
        ctx.state.record_session_cwd(&ctx.task_id, c.into());
    }
    let rc = result.returncode;
    let mut output = result.output;
    // Sudo annotations.
    let no_user = ctx.delegate_depth > 0 || ctx.unattended == Some("single_query");
    let display_home = hermes_core::home::display_hermes_home(
        &ctx.home,
        &std::env::home_dir().unwrap_or_default(),
    );
    output = guards::handle_sudo_failure(output, ctx.gateway_session, no_user, &display_home);
    let sudo_auth_failed = guards::sudo_wrong_password(&output);
    // Truncate (head 40% / tail 60%), spilling the full text.
    let max = crate::files::ops::Limits::from_config(&ctx.config).max_bytes;
    let total_chars = output.chars().count();
    let mut spill: Option<String> = None;
    if total_chars > max {
        let dir = ctx.home.join("cache").join("terminal-output");
        let path = dir.join(format!(
            "out-{}-{}-{:x}.log",
            chrono::Utc::now().timestamp(),
            std::process::id(),
            uuid::Uuid::new_v4().as_u128() as u16
        ));
        let full = guards::redact_terminal_output(&strip_ansi(&output), command, &ctx.home, false);
        if std::fs::create_dir_all(&dir).is_ok()
            && hermes_core::fsutil::atomic_write(
                &path,
                full.as_bytes(),
                hermes_core::fsutil::Mode::Force(0o600),
            )
            .is_ok()
        {
            spill = Some(path.to_string_lossy().into_owned());
        }
        output = crate::results::truncate_head_tail(&output, max);
    }
    output = strip_ansi(&output);
    output = if output.is_empty() {
        String::new()
    } else {
        guards::redact_terminal_output(output.trim(), command, &ctx.home, false)
    };
    let exit_note = guards::interpret_exit_code(command, rc);
    let hint = if rc == 0 {
        guards::annotate_masked_success(command, &output)
    } else if exit_note.is_none() {
        guards::annotate_failure(command, rc, &output)
    } else {
        None
    };
    let changed_cwd = result.cwd.as_ref().filter(|o| {
        let a = std::fs::canonicalize(o).unwrap_or_else(|_| o.into());
        let b = std::fs::canonicalize(command_cwd).unwrap_or_else(|_| command_cwd.into());
        a != b
    });
    if rc == 130 && output.contains("[Command interrupted]") {
        approval_note =
            approval_note.map(|n| format!("{}, then interrupted.", n.trim_end_matches('.')));
    }
    let mut m = Map::new();
    m.insert("output".into(), output.into());
    m.insert("exit_code".into(), rc.into());
    m.insert("error".into(), Value::Null);
    if let Some(c) = changed_cwd {
        m.insert("cwd".into(), c.clone().into());
    }
    if result.environment_recreated {
        m.insert(
            "environment_recreated".into(),
            guards::ENV_RECREATED_NOTE.into(),
        );
    }
    if let Some((req, used)) = &result.cwd_fallback {
        m.insert(
            "cwd_fallback".into(),
            guards::cwd_fallback_note(req, used).into(),
        );
    }
    if let Some(p) = spill {
        m.insert("output_total_chars".into(), total_chars.into());
        m.insert("full_output_path".into(), p.clone().into());
        m.insert(
            "truncation_note".into(),
            format!("Output exceeded the capture window (head+tail shown). Full output ({} chars) saved to {p} — search it with search_files or page it with read_file instead of re-running the command.", hermes_core::group_thousands(total_chars as u64)).into(),
        );
    }
    if let Some(n) = approval_note.filter(|n| !n.is_empty()) {
        m.insert("approval".into(), n.into());
    }
    if let Some(n) = exit_note {
        m.insert("exit_code_meaning".into(), n.into());
    }
    if let Some(h) = hint {
        m.insert("hint".into(), h.into());
    }
    if sudo_auth_failed {
        m.insert("sudo_auth_failed".into(), true.into());
    }
    pyjson::dumps(&Value::Object(m), pyjson::Style::UNICODE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn ctx(home: &Path) -> ToolCtx {
        ToolCtx::new(
            Arc::new(hermes_core::Config::default()),
            home.to_path_buf(),
            home.to_path_buf(),
        )
    }

    async fn run(c: &ToolCtx, args: Value) -> Value {
        serde_json::from_str(&handle(c.clone(), args).await.unwrap()).unwrap()
    }

    #[test]
    fn strip_ansi_removes_sequences() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m \x1b]0;t\x07ok"), "red ok");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[tokio::test]
    async fn foreground_result_shape_and_cwd_tracking() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        let c = ctx(d.path());
        let r = run(&c, json!({"command": "cd sub && echo hi"})).await;
        assert_eq!(r["output"], "hi");
        assert_eq!(r["exit_code"], 0);
        assert!(r["error"].is_null());
        // A host path (native on Windows); the shell's `pwd` below keeps its own spelling.
        assert!(Path::new(r["cwd"].as_str().unwrap()).ends_with("sub"));
        let r = run(&c, json!({"command": "pwd"})).await;
        assert!(r["output"].as_str().unwrap().ends_with("/sub"));
        let r = run(&c, json!({"command": "grep nope /dev/null"})).await;
        assert_eq!(r["exit_code"], 1);
        assert_eq!(r["exit_code_meaning"], "No matches found (not an error)");
    }

    #[tokio::test]
    async fn handler_validation_errors() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let e = handle(c.clone(), json!({"code": "print(1)"}))
            .await
            .unwrap();
        assert!(e.contains("terminal received a 'code' parameter"));
        let e = handle(c.clone(), json!({"command": "ls", "notify": true}))
            .await
            .unwrap();
        assert!(e.contains("notify only applies to background commands"));
        let e = handle(c.clone(), json!({"command": "ls", "pty": true}))
            .await
            .unwrap();
        assert!(e.contains("pty requires background=true"));
        let e = handle(c.clone(), json!({"command": "ls", "timeout": 0}))
            .await
            .unwrap();
        assert!(e.contains("timeout must be a positive number of seconds (got 0)."));
        let e = handle(
            c.clone(),
            json!({"command": "ls", "background": true, "heartbeat": -1}),
        )
        .await
        .unwrap();
        assert!(e.contains("heartbeat must be a whole number"));
        let r = run(&c, json!({"command": 5})).await;
        assert_eq!(r["error"], "Invalid command: expected string, got int");
        let r = run(&c, json!({"command": "sleep 1 & echo x"})).await;
        assert!(r["error"].as_str().unwrap().contains("'&' backgrounding"));
        let r = run(&c, json!({"command": "ls", "workdir": "/tmp;rm"})).await;
        assert_eq!(r["status"], "blocked");
    }

    #[tokio::test]
    async fn background_spawn_and_auto_background() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(d.path());
        let r = run(
            &c,
            json!({"command": "echo bg", "background": true, "notify": true}),
        )
        .await;
        assert_eq!(r["output"], "Background process started");
        assert_eq!(r["notify_on_complete"], true);
        let id = r["session_id"].as_str().unwrap().to_owned();
        let w = c.state.processes.wait(&id, Some(5), 180);
        assert_eq!(w["exit_code"], 0);
        let r = run(&c, json!({"command": "sleep 0.1 &"})).await;
        assert!(
            r["auto_backgrounded"]
                .as_str()
                .unwrap()
                .starts_with("Ran in the background")
        );
        let r = run(&c, json!({"command": "sleep 0.1", "background": true})).await;
        assert!(
            r["hint"]
                .as_str()
                .unwrap()
                .starts_with("background=true without notify_on_complete")
        );
        let r = run(&c, json!({"command": "sleep 0.1", "timeout": 900})).await;
        assert!(
            r["promoted_from_foreground"]
                .as_str()
                .unwrap()
                .starts_with("Requested foreground timeout 900s exceeds the 600s cap")
        );
    }

    #[tokio::test]
    async fn long_output_truncated_with_spill() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = hermes_core::Config::default();
        cfg.tree = json!({"tool_output": {"max_bytes": 1000}});
        let c = ToolCtx::new(Arc::new(cfg), d.path().into(), d.path().into());
        let r = run(&c, json!({"command": "seq 1 2000"})).await;
        assert!(
            r["output"]
                .as_str()
                .unwrap()
                .contains("[OUTPUT TRUNCATED - ")
        );
        let p = r["full_output_path"].as_str().unwrap();
        assert!(std::fs::read_to_string(p).unwrap().contains("\n1500\n"));
        assert_eq!(r["output_total_chars"], 8893);
    }
}
