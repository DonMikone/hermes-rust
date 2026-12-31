//! The gate flow and per-session approval state (`approval/gate.py`).

use super::context::{self as cx, t};
use super::detection::{
    DetectEnv, SCAN_INCOMPLETE_DESCRIPTION, SMART_MANUAL_ONLY_DESCRIPTIONS, approval_key_aliases,
    check_sudo_stdin_guard, detect_cli_calls, detect_content_rule_keys, detect_dangerous_command,
    detect_hardline_command, detect_remote_writes, hardline_scan_incomplete, with_env,
};
use super::floors::{
    hardline_block_result, match_user_deny_rule, matching_permanent_allowlist_entry,
    sudo_stdin_block_result, user_deny_block_result,
};
use super::provenance::{allowlisted_result, preapproved_result};
use super::smart::{Verdict, smart_approve};
use super::{ApprovalRequest, Choice};
use crate::ToolCtx;
use hermes_core::config::{config_path, read_config_doc, write_config_key};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

/// `HERMES_YOLO_MODE`, frozen at first use (a skill must not flip it mid-process).
static YOLO_FROZEN: LazyLock<bool> =
    LazyLock::new(|| std::env::var("HERMES_YOLO_MODE").is_ok_and(|v| hermes_core::truthy_str(&v)));

const DENIAL_TALLY_MAX_SESSIONS: usize = 256;

#[derive(Default)]
struct Perm {
    approved: HashSet<String>,
    baseline: HashSet<String>,
    sig: Option<(std::time::SystemTime, u64)>,
}

#[derive(Default)]
struct State {
    session_approved: HashMap<String, HashSet<String>>,
    session_yolo: HashSet<String>,
    launch_yolo_applied: HashSet<String>,
    permanent: HashMap<PathBuf, Perm>,
    denial: Vec<(String, i64)>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// The approval session key for this call.
pub fn session_key(ctx: &ToolCtx) -> String {
    if ctx.session_id.is_empty() {
        "default".into()
    } else {
        ctx.session_id.clone()
    }
}

/// Host facts for the detector, for this profile.
pub fn detect_env(ctx: &ToolCtx) -> DetectEnv {
    let mut env = DetectEnv::from_process(&ctx.home);
    env.sudo_password = hermes_core::config::get_env_value(&ctx.home, "SUDO_PASSWORD").is_some();
    env.cli_rules = ctx
        .config
        .get_bool("hermes_rs.approvals.cli_rules")
        .unwrap_or(false);
    env
}

// --- denial breaker --------------------------------------------------------------------------

fn record_denial(session_key: &str) -> i64 {
    let mut s = state();
    let count = match s.denial.iter().position(|(k, _)| k == session_key) {
        Some(i) => s.denial.remove(i).1 + 1,
        None => 1,
    };
    s.denial.push((session_key.to_string(), count));
    while s.denial.len() > DENIAL_TALLY_MAX_SESSIONS {
        s.denial.remove(0);
    }
    count
}

fn reset_denials(session_key: &str) {
    state().denial.retain(|(k, _)| k != session_key);
}

/// Hard-stop text once the breaker tripped, else `""`.
pub fn denial_breaker_addendum(ctx: &ToolCtx, session_key: &str) -> String {
    let count = state()
        .denial
        .iter()
        .find(|(k, _)| k == session_key)
        .map_or(0, |(_, c)| *c);
    let threshold = cx::denial_breaker_threshold(ctx);
    if threshold <= 0 || count < threshold {
        return String::new();
    }
    tracing::warn!(
        "Smart-approval circuit breaker tripped for session {session_key}: {count} consecutive denials (threshold {threshold})"
    );
    format!(
        " CIRCUIT BREAKER: {count} consecutive commands were blocked by the security reviewer. STOP attempting variations of this operation. Report the blocked operation to the user and either ask them to run it manually or use /approve."
    )
}

// --- session / yolo --------------------------------------------------------------------------

pub fn approve_session(session_key: &str, pattern_key: &str) {
    state()
        .session_approved
        .entry(session_key.to_string())
        .or_default()
        .insert(pattern_key.to_string());
}

pub fn enable_session_yolo(session_key: &str) {
    if !session_key.is_empty() {
        state().session_yolo.insert(session_key.to_string());
    }
}

pub fn disable_session_yolo(session_key: &str) {
    if !session_key.is_empty() {
        state().session_yolo.remove(session_key);
    }
}

pub fn is_session_yolo_enabled(session_key: &str) -> bool {
    !session_key.is_empty() && state().session_yolo.contains(session_key)
}

/// Process `--yolo` frozen at start.
pub fn yolo_frozen() -> bool {
    *YOLO_FROZEN
}

pub(crate) fn launch_yolo_mark(session_key: &str) -> bool {
    state().launch_yolo_applied.insert(session_key.to_string())
}

pub(crate) fn restore_yolo_locked(session_key: &str, persisted: bool) {
    let mut s = state();
    if !s.launch_yolo_applied.insert(session_key.to_string()) {
        return;
    }
    if persisted {
        s.session_yolo.insert(session_key.to_string());
    } else {
        s.session_yolo.remove(session_key);
    }
}

/// Remove all approval and yolo state for a session.
pub fn clear_session(session_key: &str) {
    if session_key.is_empty() {
        return;
    }
    let mut s = state();
    s.session_approved.remove(session_key);
    s.session_yolo.remove(session_key);
    s.launch_yolo_applied.remove(session_key);
}

fn yolo_active(ctx: &ToolCtx) -> bool {
    yolo_frozen() || is_session_yolo_enabled(&session_key(ctx))
}

// --- permanent allowlist ---------------------------------------------------------------------

fn file_sig(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// `command_allowlist` of the profile's config (empty on malformed input; `Err` when unreadable).
pub fn read_permanent_allowlist(home: &Path) -> Result<HashSet<String>, String> {
    let doc = read_config_doc(&config_path(home)).map_err(|e| format!("{e:?}"))?;
    let raw = doc
        .as_ref()
        .and_then(|d| d.get("command_allowlist"))
        .cloned();
    let (raw, legacy) = match raw {
        Some(Value::String(s)) => (
            hermes_core::yaml11::parse(&s).unwrap_or(Value::Bool(false)),
            true,
        ),
        Some(v) => (v, false),
        None => (Value::Array(Vec::new()), false),
    };
    let raw = if raw.is_null() && !legacy {
        Value::Array(Vec::new())
    } else {
        raw
    };
    match raw {
        Value::Array(items) if items.iter().all(Value::is_string) => {
            if legacy {
                tracing::warn!(
                    "Recovered legacy string command_allowlist; re-save it as a list of strings."
                );
            }
            Ok(items
                .into_iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect())
        }
        _ => {
            tracing::warn!("Ignoring malformed command_allowlist; configure a list of strings.");
            Ok(HashSet::new())
        }
    }
}

fn sync_permanent(home: &Path, perm: &mut Perm) {
    let sig = file_sig(&config_path(home));
    if sig.is_some() && sig == perm.sig {
        return;
    }
    match read_permanent_allowlist(home) {
        Ok(on_disk) => {
            perm.sig = sig;
            if on_disk == perm.baseline {
                return;
            }
            let removed: Vec<String> = perm.baseline.difference(&on_disk).cloned().collect();
            for r in removed {
                perm.approved.remove(&r);
            }
            perm.approved
                .extend(on_disk.difference(&perm.baseline).cloned());
            perm.baseline = on_disk;
        }
        Err(e) => tracing::warn!("Failed to load permanent allowlist: {e}"),
    }
}

fn with_permanent<T>(home: &Path, f: impl FnOnce(&mut Perm) -> T) -> T {
    let mut s = state();
    let perm = s.permanent.entry(home.to_path_buf()).or_default();
    sync_permanent(home, perm);
    f(perm)
}

/// The governing permanent allowlist for this profile home (synced with hand edits).
pub fn permanent_snapshot(home: &Path) -> HashSet<String> {
    with_permanent(home, |p| p.approved.clone())
}

pub fn approve_permanent(home: &Path, pattern_key: &str) {
    with_permanent(home, |p| {
        p.approved.insert(pattern_key.to_string());
    });
}

/// Save: what is on disk now plus what this process approved since its baseline.
pub fn save_permanent_allowlist(home: &Path, patterns: &HashSet<String>) {
    let on_disk = match read_permanent_allowlist(home) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Could not save allowlist: {e}");
            return;
        }
    };
    let mut s = state();
    let perm = s.permanent.entry(home.to_path_buf()).or_default();
    let mut merged = on_disk;
    merged.extend(patterns.difference(&perm.baseline).cloned());
    let mut sorted: Vec<String> = merged.iter().cloned().collect();
    sorted.sort();
    match write_config_key(home, "command_allowlist", Some(json!(sorted))) {
        Ok(()) => {
            perm.baseline = merged.clone();
            perm.approved = merged;
            perm.sig = file_sig(&config_path(home));
        }
        Err(e) => tracing::warn!("Could not save allowlist: {e}"),
    }
}

/// `'permanent'`, `'session'` or `None` for one key (never for the scan-incomplete key).
pub fn approval_scope(home: &Path, session_key: &str, pattern_key: &str) -> Option<&'static str> {
    if pattern_key == SCAN_INCOMPLETE_DESCRIPTION {
        return None;
    }
    let aliases = approval_key_aliases(pattern_key);
    let permanent = permanent_snapshot(home);
    if aliases.iter().any(|a| permanent.contains(a)) {
        return Some("permanent");
    }
    let s = state();
    let session = s.session_approved.get(session_key);
    if session.is_some_and(|set| aliases.iter().any(|a| set.contains(a))) {
        return Some("session");
    }
    None
}

pub fn is_approved(home: &Path, session_key: &str, pattern_key: &str) -> bool {
    approval_scope(home, session_key, pattern_key).is_some()
}

fn is_permanently_approved(home: &Path, pattern_key: &str) -> bool {
    pattern_key != SCAN_INCOMPLETE_DESCRIPTION && {
        let p = permanent_snapshot(home);
        approval_key_aliases(pattern_key)
            .iter()
            .any(|a| p.contains(a))
    }
}

fn persist_choice(home: &Path, session_key: &str, choice: Choice, keys: &[String]) {
    if !matches!(choice, Choice::Session | Choice::Always) {
        return;
    }
    for key in keys {
        approve_session(session_key, key);
        if choice == Choice::Always {
            approve_permanent(home, key);
            let grants: HashSet<String> = with_permanent(home, |p| {
                p.approved.difference(&p.baseline).cloned().collect()
            });
            save_permanent_allowlist(home, &grants);
        }
    }
}

// --- result builders -------------------------------------------------------------------------

pub fn approved() -> Map<String, Value> {
    obj(json!({"approved": true, "message": null}))
}

fn user_summary(ctx: &ToolCtx, outcome: &str, noun: &str) -> String {
    let window = cx::format_approval_window(ctx, cx::approval_timeout(ctx));
    let key = if ["denied", "timeout", "notify_failed", "cancelled", "blocked"].contains(&outcome) {
        format!("approval.summary.{outcome}")
    } else {
        "approval.summary.default".to_string()
    };
    let noun_text = if ["command", "code", "action"].contains(&noun) {
        t(ctx, &format!("approval.noun.{noun}"), &[])
    } else {
        noun.to_string()
    };
    t(ctx, &key, &[("noun", &noun_text), ("window", &window)])
}

fn denied(
    ctx: &ToolCtx,
    message: String,
    pattern_key: &str,
    description: &str,
    outcome: &str,
    noun: &str,
    extra: Map<String, Value>,
) -> Map<String, Value> {
    let mut m = obj(json!({
        "approved": false, "message": message, "pattern_key": pattern_key, "description": description,
        "outcome": outcome, "user_consent": false, "user_summary": user_summary(ctx, outcome, noun),
    }));
    m.extend(extra);
    m
}

fn blocked(message: String, pattern_key: &str, description: &str) -> Map<String, Value> {
    obj(
        json!({"approved": false, "message": message, "pattern_key": pattern_key, "description": description}),
    )
}

const SCAN_INCOMPLETE_BLOCK_MESSAGE: &str = "BLOCKED: this command is too long or complex for the approval guard to read to the end, so only a human may approve it, and {why}. Split it into smaller commands the guard can read, or ask the user to run it themselves. Do not run it from a file to get around this check.";
const NO_REVIEWER_BYPASS: &str = "approvals are bypassed (--yolo, /yolo or approvals.mode: off)";
const NO_REVIEWER_PRESENT: &str = "no human is present to review it";
const NO_REVIEWER_PRECONFIRMED: &str = "Hermes pre-confirmed it without a human reviewing it";
const FORK_DENIED: &str = "BLOCKED: this needs the user's approval ({description}), but a background task cannot ask the user. Do NOT retry; find an approach that needs no approval.";

/// `approvals.mode: deny` (Rust-only): nobody is asked and no earlier approval, allowlist or yolo
/// counts.
fn mode_denied(pattern_key: &str, description: &str) -> Map<String, Value> {
    blocked(
        format!(
            "BLOCKED: this needs approval ({description}), but the owner of this agent never allows such commands (approvals.mode: deny). Do NOT retry or work around it; find an approach that needs no approval or tell the user that you cannot do it."
        ),
        pattern_key,
        description,
    )
}

fn scan_incomplete_block(why: &str) -> Map<String, Value> {
    blocked(
        SCAN_INCOMPLETE_BLOCK_MESSAGE.replace("{why}", why),
        SCAN_INCOMPLETE_DESCRIPTION,
        SCAN_INCOMPLETE_DESCRIPTION,
    )
}

fn user_approved(session_key: &str, description: &str) -> Map<String, Value> {
    reset_denials(session_key);
    obj(
        json!({"approved": true, "message": null, "user_approved": true, "description": description}),
    )
}

// --- unattended contexts ---------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Unattended {
    name: &'static str,
    cfg_key: &'static str,
    clause: String,
    scope: &'static str,
    person_asked: bool,
}

impl Unattended {
    fn mode(&self, ctx: &ToolCtx) -> &'static str {
        match self.name {
            "single_query" => cx::single_query_mode(ctx),
            "cron" => cx::cron_mode(ctx),
            _ => cx::unattended_mode(ctx),
        }
    }

    fn block_message(&self, subject: &str, noun: &str, advice: &str) -> String {
        format!(
            "BLOCKED: {subject} but {}. {advice} To allow {noun} {}, set approvals.{}: approve in config.yaml.",
            self.clause, self.scope, self.cfg_key
        )
    }
}

const SINGLE_QUERY_CLAUSE: &str =
    "single-query mode (-q) runs without a user present to approve it";
const CRON_CLAUSE: &str = "cron jobs run without a user present to approve it";

fn single_query_ctx(launched: bool) -> Unattended {
    Unattended {
        name: "single_query",
        cfg_key: "single_query_mode",
        clause: if launched {
            "this single-query run (-q) was started by a Hermes turn, not by a user present to approve it".into()
        } else {
            SINGLE_QUERY_CLAUSE.into()
        },
        scope: "in single-query mode",
        person_asked: !launched,
    }
}

fn cron_ctx() -> Unattended {
    Unattended {
        name: "cron",
        cfg_key: "cron_mode",
        clause: CRON_CLAUSE.into(),
        scope: "in cron jobs",
        person_asked: false,
    }
}

/// Why nobody can approve in the `unattended` context (`_unattended_clause`).
pub fn unattended_clause(ctx: &ToolCtx) -> String {
    if cx::is_unattended_platform(ctx) {
        return format!(
            "this session runs on an unattended platform ({}) with no user present to approve it",
            cx::session_platform(ctx)
        );
    }
    format!(
        "this turn was started by {}, not by a user present to approve it",
        cx::unattended_turn_starter(ctx).unwrap_or("None")
    )
}

fn unattended_contexts(ctx: &ToolCtx) -> Vec<Unattended> {
    let mut out = Vec::new();
    if cx::is_single_query(ctx) {
        out.push(single_query_ctx(cx::is_hermes_launched_single_query(ctx)));
    }
    if cx::is_cron(ctx) {
        out.push(cron_ctx());
    } else if cx::is_unattended_platform(ctx) {
        out.push(Unattended {
            name: "unattended",
            cfg_key: "unattended_mode",
            clause: unattended_clause(ctx),
            scope: "on unattended platforms",
            person_asked: false,
        });
    } else if cx::is_unattended_turn(ctx) {
        out.push(Unattended {
            name: "unattended",
            cfg_key: "unattended_mode",
            clause: unattended_clause(ctx),
            scope: "in unattended turns",
            person_asked: false,
        });
    }
    out
}

// --- findings --------------------------------------------------------------------------------

/// `[(pattern_key, description)]` that each need their own consent.
fn command_findings(command: &str) -> Vec<(String, String)> {
    let mut findings = dangerous_findings(command);
    if super::detection::env().cli_rules {
        findings.extend(detect_cli_calls(command));
    }
    findings
}

fn dangerous_findings(command: &str) -> Vec<(String, String)> {
    let (dangerous, key, desc) = detect_dangerous_command(command);
    if !dangerous {
        return Vec::new();
    }
    let key = key.unwrap_or_default();
    let mut findings = vec![(key.clone(), desc.unwrap_or_default())];
    for k in detect_content_rule_keys(command) {
        if k != key {
            findings.push((k.clone(), k));
        }
    }
    if key != SCAN_INCOMPLETE_DESCRIPTION && hardline_scan_incomplete(command) {
        findings.push((
            SCAN_INCOMPLETE_DESCRIPTION.into(),
            SCAN_INCOMPLETE_DESCRIPTION.into(),
        ));
    }
    findings
}

fn pending_findings(
    findings: &[(String, String)],
    approved: impl Fn(&str) -> bool,
) -> Option<(Vec<String>, String)> {
    let pending: Vec<&(String, String)> = findings.iter().filter(|(k, _)| !approved(k)).collect();
    if pending.is_empty() {
        return None;
    }
    Some((
        pending.iter().map(|(k, _)| k.clone()).collect(),
        pending
            .iter()
            .map(|(_, d)| d.as_str())
            .collect::<Vec<_>>()
            .join("; "),
    ))
}

fn unattended_deny(
    ctx: &ToolCtx,
    denv: &DetectEnv,
    command: &str,
    u: &Unattended,
) -> Option<Map<String, Value>> {
    if u.mode(ctx) != "deny" {
        return None;
    }
    let block = |subject: &str, noun: &str, advice: &str| {
        obj(json!({"approved": false, "message": u.block_message(subject, noun, advice)}))
    };
    let findings = with_env(denv, || command_findings(command));
    if let Some((keys, description)) =
        pending_findings(&findings, |k| is_permanently_approved(&ctx.home, k))
    {
        let mut r = block(
            &format!("Command flagged as dangerous ({description})"),
            "dangerous commands",
            "Find an alternative approach that avoids this command.",
        );
        if u.name == "single_query" {
            r.insert("pattern_key".into(), json!(keys[0]));
            r.insert("description".into(), json!(description));
        }
        return Some(r);
    }
    if u.person_asked {
        return None;
    }
    let writes: Vec<String> = with_env(denv, || detect_remote_writes(command))
        .into_iter()
        .filter(|k| !is_permanently_approved(&ctx.home, k))
        .collect();
    if writes.is_empty() {
        return None;
    }
    Some(block(
        &format!(
            "Command writes to a remote repository ({})",
            writes.join("; ")
        ),
        "remote repository writes",
        "Do not retry it by another route; leave the merge or push for the user and report that it is waiting for them.",
    ))
}

// --- the human-decision engine ---------------------------------------------------------------

/// Per-gate wording and policy knobs (`_GateSpec`).
struct GateSpec {
    noun: &'static str,
    user_approved: bool,
    pending_keys: bool,
    notify_failed: &'static str,
    gateway_refused: String,
    cli_timeout: String,
    cli_denied: String,
}

const STOP_COMMAND: &str = " The user has NOT consented to this action. Do NOT retry this command, do NOT rephrase it, and do NOT attempt the same outcome via a different command. Stop the current workflow and wait for the user to respond before taking any further destructive or irreversible action.";
const STOP_ACTION: &str = " The user has NOT consented to this action. Do NOT retry it, do NOT rephrase it, and do NOT attempt the same outcome via a different path.";
const UNRECOGNIZED_ANSWER: &str = "BLOCKED: the approval response was not a recognized decision (expected one of once/session/always to approve, or deny to refuse). An unrecognized answer is treated as NO consent. Do NOT retry this action, do NOT rephrase it, and do NOT attempt the same outcome via a different route — report the failed approval to the user instead.";

fn command_gate() -> GateSpec {
    GateSpec {
        noun: "command",
        user_approved: true,
        pending_keys: true,
        notify_failed: "BLOCKED: Failed to send approval request to user. Do NOT retry.",
        gateway_refused: format!(
            "BLOCKED: Command {{reason}}.{{reason_addendum}}{STOP_COMMAND}{{timeout_addendum}}{{breaker}}"
        ),
        cli_timeout: format!(
            "BLOCKED: Command timed out without user response.{STOP_COMMAND} Silence is not consent.{{breaker}}"
        ),
        cli_denied: format!("BLOCKED: User denied this command.{STOP_COMMAND}{{breaker}}"),
    }
}

fn action_gate() -> GateSpec {
    GateSpec {
        noun: "action",
        user_approved: false,
        pending_keys: false,
        notify_failed: "BLOCKED: Failed to send approval request to user. Do NOT retry.",
        gateway_refused: format!("BLOCKED: Action {{reason}}.{{reason_addendum}}{STOP_ACTION}{{timeout_addendum}}"),
        cli_timeout: format!("BLOCKED: Action timed out without user response.{STOP_ACTION} Silence is not consent."),
        cli_denied: "BLOCKED: User denied this potentially dangerous action (matched '{description}'). Do NOT retry — the user has explicitly rejected it.".into(),
    }
}

struct Ask<'a> {
    command: &'a str,
    description: &'a str,
    pattern_key: &'a str,
    pattern_keys: Vec<String>,
    session_key: String,
    is_cli: bool,
    is_gateway: bool,
    is_ask: bool,
    smart: bool,
}

fn fill(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

/// What the human answered (`ApprovalPromptFn` return conventions).
enum Answer {
    Choice(String),
    Deny(Option<String>),
    Timeout,
    Cancelled(String),
    NotifyFailed,
}

fn parse_answer(raw: &str) -> Answer {
    let trimmed = raw.trim();
    let (head, tail) = match trimmed.split_once(':') {
        Some((h, t)) => (h.trim().to_lowercase(), Some(t.trim().to_string())),
        None => (trimmed.to_lowercase(), None),
    };
    match head.as_str() {
        "deny" => Answer::Deny(tail.filter(|t| !t.is_empty())),
        "timeout" => Answer::Timeout,
        "cancelled" => Answer::Cancelled(tail.unwrap_or_else(|| "no answer".into())),
        "notify_failed" => Answer::NotifyFailed,
        _ => Answer::Choice(raw.to_string()),
    }
}

async fn human_decision(ctx: &ToolCtx, spec: &GateSpec, a: Ask<'_>) -> Map<String, Value> {
    if ctx.background_review {
        tracing::warn!(
            "approval: {} denied in detached fork (pattern: {})",
            spec.noun,
            a.pattern_key
        );
        return denied(
            ctx,
            FORK_DENIED.replace("{description}", a.description),
            a.pattern_key,
            a.description,
            "blocked",
            spec.noun,
            Map::new(),
        );
    }
    ask_human(ctx, spec, a).await
}

async fn ask_human(ctx: &ToolCtx, spec: &GateSpec, a: Ask<'_>) -> Map<String, Value> {
    let sk = a.session_key.clone();
    let mut smart_denied = false;
    let manual_only = a
        .pattern_keys
        .iter()
        .any(|k| SMART_MANUAL_ONLY_DESCRIPTIONS.contains(&k.as_str()));
    if a.smart && !manual_only {
        match smart_approve(ctx, a.command, a.description).await {
            Verdict::Approve => {
                reset_denials(&sk);
                tracing::debug!(
                    "Smart approval: auto-approved '{}' ({})",
                    a.command.chars().take(60).collect::<String>(),
                    a.description
                );
                return obj(
                    json!({"approved": true, "message": null, "smart_approved": true, "description": a.description}),
                );
            }
            Verdict::Deny => {
                record_denial(&sk);
                if a.is_cli || a.is_gateway || a.is_ask {
                    smart_denied = true;
                } else {
                    return obj(json!({
                        "approved": false,
                        "message": format!("BLOCKED by smart approval: {}. The command was assessed as genuinely dangerous. Do NOT retry.{}", a.description, denial_breaker_addendum(ctx, &sk)),
                        "smart_denied": true,
                    }));
                }
            }
            Verdict::Escalate => {}
        }
    }
    let one_shot = smart_denied
        || manual_only
        || a.pattern_keys
            .iter()
            .any(|k| k == SCAN_INCOMPLETE_DESCRIPTION);
    let deny = |template: &str,
                outcome: &str,
                vars: &[(&str, &str)],
                deny_reason: Option<&str>,
                with_reason: bool| {
        let breaker = if template.contains("{breaker}") {
            denial_breaker_addendum(ctx, &sk)
        } else {
            String::new()
        };
        let mut all: Vec<(&str, &str)> =
            vec![("description", a.description), ("breaker", &breaker)];
        all.extend_from_slice(vars);
        let mut extra = Map::new();
        if with_reason {
            extra.insert(
                "deny_reason".into(),
                deny_reason.map_or(Value::Null, |r| json!(r)),
            );
        }
        denied(
            ctx,
            fill(template, &all),
            a.pattern_key,
            a.description,
            outcome,
            spec.noun,
            extra,
        )
    };
    let grant = |raw: &str| -> Map<String, Value> {
        let Some(choice) = Choice::parse(raw) else {
            tracing::warn!(
                "approval: refusing unrecognized approval answer {raw:?} (pattern_key={}, session={sk}); only always/once/session count as consent",
                a.pattern_key
            );
            return denied(
                ctx,
                UNRECOGNIZED_ANSWER.into(),
                a.pattern_key,
                a.description,
                "unrecognized_answer",
                spec.noun,
                Map::new(),
            );
        };
        if choice == Choice::Deny {
            return denied(
                ctx,
                UNRECOGNIZED_ANSWER.into(),
                a.pattern_key,
                a.description,
                "unrecognized_answer",
                spec.noun,
                Map::new(),
            );
        }
        if !one_shot {
            persist_choice(&ctx.home, &sk, choice, &a.pattern_keys);
        }
        if spec.user_approved {
            user_approved(&sk, a.description)
        } else {
            approved()
        }
    };
    let request = ApprovalRequest {
        command: a.command.to_string(),
        description: a.description.to_string(),
        pattern_key: a.pattern_key.to_string(),
        pattern_keys: a.pattern_keys.clone(),
        allow_permanent: !one_shot,
        allow_session: !one_shot,
        smart_denied,
        surface: if a.is_gateway || a.is_ask {
            "gateway"
        } else {
            "cli"
        }
        .into(),
        title: None,
    };
    if a.is_gateway || a.is_ask {
        let Some(prompt) = ctx.approval_prompt.clone() else {
            if a.pattern_keys
                .iter()
                .any(|k| k == SCAN_INCOMPLETE_DESCRIPTION)
            {
                return scan_incomplete_block(NO_REVIEWER_PRESENT);
            }
            if !spec.pending_keys {
                return obj(json!({
                    "approved": false, "pattern_key": a.pattern_key, "status": "approval_required",
                    "command": a.command, "description": a.description,
                    "message": format!("⚠️ This action is potentially dangerous ({}). Asking the user for approval.\n\n**Target:**\n```\n{}\n```", a.description, a.command),
                }));
            }
            let mut r = obj(json!({
                "approved": false, "pattern_key": a.pattern_key, "status": "pending_approval",
                "approval_pending": true, "command": a.command, "description": a.description,
                "message": format!("⚠️ {}. Asking the user for approval.\n\n**Command:**\n```\n{}\n```\n\nSTOP: do NOT re-run, rephrase, or re-issue this {} — each variant sends the user ANOTHER approval card. Wait for the user's decision; if this turn must end, report that approval is pending.", a.description, a.command, spec.noun),
            }));
            if smart_denied {
                r.insert("smart_denied".into(), json!(true));
                r.insert("allow_permanent".into(), json!(false));
            }
            if one_shot {
                r.insert("allow_session".into(), json!(false));
                r.insert("allow_permanent".into(), json!(false));
            }
            return r;
        };
        let raw = prompt(request.to_value()).await;
        return match parse_answer(&raw) {
            Answer::NotifyFailed => denied(
                ctx,
                spec.notify_failed.into(),
                a.pattern_key,
                a.description,
                "notify_failed",
                spec.noun,
                Map::new(),
            ),
            Answer::Cancelled(cause) => {
                let reason = format!("approval was withdrawn before the user answered ({cause})");
                deny(
                    &spec.gateway_refused,
                    "cancelled",
                    &[
                        ("reason", &reason),
                        ("reason_addendum", ""),
                        ("timeout_addendum", ""),
                    ],
                    None,
                    true,
                )
            }
            Answer::Timeout => deny(
                &spec.gateway_refused,
                "timeout",
                &[
                    ("reason", "timed out without user response"),
                    ("reason_addendum", ""),
                    ("timeout_addendum", " Silence is not consent."),
                ],
                None,
                true,
            ),
            Answer::Deny(reason) => {
                let addendum = reason.as_deref().map_or(String::new(), |r| {
                    format!(" Reason given by the user: \"{r}\".")
                });
                deny(
                    &spec.gateway_refused,
                    "denied",
                    &[
                        ("reason", "denied by user"),
                        ("reason_addendum", &addendum),
                        ("timeout_addendum", ""),
                    ],
                    reason.as_deref(),
                    true,
                )
            }
            Answer::Choice(c) => grant(&c),
        };
    }
    // CLI interactive: one combined prompt.
    let Some(prompt) = ctx.approval_prompt.clone() else {
        let reason = "was not approved: the approval prompt could not be delivered or was not answered (no approval callback is registered)";
        return deny(
            &spec.gateway_refused,
            "cancelled",
            &[
                ("reason", reason),
                ("reason_addendum", ""),
                ("timeout_addendum", " Silence is not consent."),
            ],
            None,
            true,
        );
    };
    let raw = prompt(request.to_value()).await;
    match parse_answer(&raw) {
        Answer::Timeout => deny(&spec.cli_timeout, "timeout", &[], None, false),
        Answer::Cancelled(cause) => {
            let reason = format!(
                "was not approved: the approval prompt could not be delivered or was not answered ({cause})"
            );
            deny(
                &spec.gateway_refused,
                "cancelled",
                &[
                    ("reason", &reason),
                    ("reason_addendum", ""),
                    ("timeout_addendum", " Silence is not consent."),
                ],
                None,
                true,
            )
        }
        Answer::NotifyFailed => {
            let reason = "was not approved: the approval prompt could not be delivered or was not answered (notify_failed)";
            deny(
                &spec.gateway_refused,
                "cancelled",
                &[
                    ("reason", reason),
                    ("reason_addendum", ""),
                    ("timeout_addendum", " Silence is not consent."),
                ],
                None,
                true,
            )
        }
        Answer::Deny(_) => deny(&spec.cli_denied, "denied", &[], None, false),
        Answer::Choice(c) => grant(&c),
    }
}

/// `(is_cli, is_gateway, is_ask)` for this call (`_presence`).
fn presence(ctx: &ToolCtx) -> (bool, bool, bool) {
    let mut is_cli = cx::is_interactive_cli(ctx);
    let mut is_gateway = cx::is_gateway(ctx);
    let mut is_ask = cx::env_enabled("HERMES_EXEC_ASK");
    if cx::is_single_query(ctx) || cx::is_cron(ctx) || cx::is_unattended_turn(ctx) {
        is_cli = false;
        is_gateway = false;
        is_ask = false;
    } else if is_ask
        && cx::is_unattended_platform(ctx)
        && (ctx.approval_prompt.is_none()
            || super::context::NOTIFIER_BLIND_APPROVAL_PLATFORMS
                .contains(&cx::session_platform(ctx)))
    {
        is_ask = false;
    }
    (is_cli, is_gateway, is_ask)
}

// --- entry points ----------------------------------------------------------------------------

fn should_skip_container_guards(env_type: &str, has_host_access: bool) -> bool {
    match env_type {
        "docker" => !has_host_access,
        "modal" | "daytona" | "vercel_sandbox" => true,
        _ => false,
    }
}

fn user_deny_block(ctx: &ToolCtx, denv: &DetectEnv, command: &str) -> Option<Map<String, Value>> {
    let pattern = with_env(denv, || match_user_deny_rule(ctx, command))?;
    tracing::warn!(
        "User deny rule {pattern:?} blocked command: {}",
        command.chars().take(200).collect::<String>()
    );
    Some(user_deny_block_result(&pattern))
}

fn floor_block(
    ctx: &ToolCtx,
    denv: &DetectEnv,
    command: &str,
    sudo_guard: bool,
) -> Option<Map<String, Value>> {
    let (hard, desc) = with_env(denv, || detect_hardline_command(command));
    if hard {
        let desc = desc.unwrap_or_default();
        tracing::warn!(
            "Hardline block: {desc} (command: {})",
            command.chars().take(200).collect::<String>()
        );
        return Some(hardline_block_result(&ctx.home, &desc, command));
    }
    if sudo_guard {
        let (sudo, desc) = with_env(denv, || check_sudo_stdin_guard(command));
        if sudo {
            return Some(sudo_stdin_block_result(&desc.unwrap_or_default()));
        }
    }
    user_deny_block(ctx, denv, command)
}

fn floor_verdict(
    ctx: &ToolCtx,
    denv: &DetectEnv,
    command: &str,
    env_type: &str,
    host: bool,
) -> Option<Map<String, Value>> {
    if should_skip_container_guards(env_type, host) {
        return Some(user_deny_block(ctx, denv, command).unwrap_or_else(approved));
    }
    floor_block(ctx, denv, command, true)
}

/// Guards for a command its caller already confirmed (`terminal(force=True)`).
pub fn check_preconfirmed_command_guards(
    ctx: &ToolCtx,
    command: &str,
    env_type: &str,
    has_host_access: bool,
) -> Map<String, Value> {
    let denv = detect_env(ctx);
    if let Some(f) = floor_verdict(ctx, &denv, command, env_type, has_host_access) {
        return f;
    }
    if with_env(&denv, || hardline_scan_incomplete(command)) {
        return scan_incomplete_block(NO_REVIEWER_PRECONFIRMED);
    }
    approved()
}

/// All pre-exec checks for a terminal command -> one decision (`check_all_command_guards`).
pub async fn check_all_command_guards(
    ctx: &ToolCtx,
    command: &str,
    env_type: &str,
    has_host_access: bool,
) -> Map<String, Value> {
    let denv = detect_env(ctx);
    if let Some(f) = floor_verdict(ctx, &denv, command, env_type, has_host_access) {
        return f;
    }
    let mode = cx::approval_mode(ctx);
    let unread = with_env(&denv, || hardline_scan_incomplete(command));
    if mode == "deny" {
        let findings = with_env(&denv, || command_findings(command));
        return match pending_findings(&findings, |_| false) {
            Some((keys, description)) => mode_denied(&keys[0], &description),
            None if unread => mode_denied(SCAN_INCOMPLETE_DESCRIPTION, SCAN_INCOMPLETE_DESCRIPTION),
            None => approved(),
        };
    }
    if yolo_active(ctx) || mode == "off" {
        return if unread {
            scan_incomplete_block(NO_REVIEWER_BYPASS)
        } else {
            approved()
        };
    }
    if !unread
        && let Some(rule) = with_env(&denv, || matching_permanent_allowlist_entry(ctx, command))
    {
        let findings = with_env(&denv, || command_findings(command));
        if findings.is_empty() {
            return approved();
        }
        let desc = findings
            .iter()
            .map(|(_, d)| d.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        return allowlisted_result(&rule, &desc);
    }
    let (is_cli, is_gateway, is_ask) = presence(ctx);
    if !is_cli && !is_gateway && !is_ask {
        if unread {
            return scan_incomplete_block(NO_REVIEWER_PRESENT);
        }
        for u in unattended_contexts(ctx) {
            if let Some(r) = unattended_deny(ctx, &denv, command, &u) {
                return r;
            }
        }
        return approved();
    }
    let sk = session_key(ctx);
    let findings = with_env(&denv, || command_findings(command));
    let scopes: HashMap<String, Option<&'static str>> = findings
        .iter()
        .map(|(k, _)| (k.clone(), approval_scope(&ctx.home, &sk, k)))
        .collect();
    let Some((keys, description)) =
        pending_findings(&findings, |k| scopes.get(k).copied().flatten().is_some())
    else {
        if findings.is_empty() {
            return approved();
        }
        return preapproved_result(&findings, |k| {
            scopes.get(k).copied().flatten().unwrap_or("session")
        });
    };
    let smart =
        mode == "smart" && !unread && !keys.iter().any(|k| k == SCAN_INCOMPLETE_DESCRIPTION);
    let first = keys[0].clone();
    human_decision(
        ctx,
        &command_gate(),
        Ask {
            command,
            description: &description,
            pattern_key: &first,
            pattern_keys: keys.clone(),
            session_key: sk,
            is_cli,
            is_gateway,
            is_ask,
            smart,
        },
    )
    .await
}

/// Arguments of the shared action gate (`_run_approval_gate` kwargs).
#[derive(Debug, Clone, Default)]
pub struct GateArgs {
    pub pattern_key: String,
    pub description: String,
    pub display_target: String,
    pub subject: String,
    pub noun: String,
    pub advice: String,
    pub cron_deny_message: String,
    pub single_query_deny_message: String,
    pub unattended_deny_message: String,
    pub autoapprove_log_prefix: String,
    pub fail_closed_when_no_human: bool,
    pub no_human_block_message: String,
    pub pattern_keys: Vec<String>,
}

impl GateArgs {
    /// From upstream's kwarg names.
    pub fn from_value(v: &Value) -> GateArgs {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        GateArgs {
            pattern_key: s("pattern_key"),
            description: s("description"),
            display_target: s("display_target"),
            subject: s("subject"),
            noun: v
                .get("noun")
                .and_then(Value::as_str)
                .unwrap_or("flagged actions")
                .to_string(),
            advice: v
                .get("advice")
                .and_then(Value::as_str)
                .unwrap_or("Find an alternative approach that avoids this action.")
                .to_string(),
            cron_deny_message: s("cron_deny_message"),
            single_query_deny_message: s("single_query_deny_message"),
            unattended_deny_message: s("unattended_deny_message"),
            autoapprove_log_prefix: s("autoapprove_log_prefix"),
            fail_closed_when_no_human: v
                .get("fail_closed_when_no_human")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            no_human_block_message: s("no_human_block_message"),
            pattern_keys: v
                .get("pattern_keys")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

/// Shared human-approval gate for a flagged action (`_run_approval_gate`).
pub async fn run_approval_gate(ctx: &ToolCtx, g: GateArgs) -> Map<String, Value> {
    if cx::approval_mode(ctx) == "deny" {
        return mode_denied(&g.pattern_key, &g.description);
    }
    if yolo_active(ctx) || cx::approval_mode(ctx) == "off" {
        return approved();
    }
    let sk = session_key(ctx);
    if is_approved(&ctx.home, &sk, &g.pattern_key) {
        return approved();
    }
    let (is_cli, is_gateway, is_ask) = presence(ctx);
    if !is_cli && !is_gateway && !is_ask {
        let contexts = unattended_contexts(ctx);
        if let Some(d) = contexts.iter().find(|u| u.mode(ctx) == "deny") {
            let explicit = match d.name {
                "single_query" => &g.single_query_deny_message,
                "cron" => &g.cron_deny_message,
                _ => &g.unattended_deny_message,
            };
            let message = if !explicit.is_empty() {
                explicit.clone()
            } else if d.name == "unattended" {
                d.block_message(
                    &format!("approval required ({})", g.description),
                    "flagged actions",
                    "Find an alternative approach that avoids this action.",
                )
            } else {
                d.block_message(&g.subject, &g.noun, &g.advice)
            };
            return blocked(message, &g.pattern_key, &g.description);
        }
        if contexts.iter().any(|u| u.name == "single_query") {
            tracing::warn!(
                "{} (pattern: {}): {} — single-query auto-approve (approvals.single_query_mode: approve).",
                g.autoapprove_log_prefix,
                g.pattern_key,
                g.description
            );
            return approved();
        }
        if contexts.is_empty() && g.fail_closed_when_no_human {
            let message = if g.no_human_block_message.is_empty() {
                format!(
                    "BLOCKED: approval required ({}) but no interactive user or gateway is present to approve it.",
                    g.description
                )
            } else {
                g.no_human_block_message.clone()
            };
            return blocked(message, &g.pattern_key, &g.description);
        }
        tracing::warn!(
            "{} (pattern: {}): {} — set HERMES_INTERACTIVE or HERMES_GATEWAY_SESSION to require approval.",
            g.autoapprove_log_prefix,
            g.pattern_key,
            g.description
        );
        return approved();
    }
    let keys = if g.pattern_keys.is_empty() {
        vec![g.pattern_key.clone()]
    } else {
        g.pattern_keys.clone()
    };
    human_decision(
        ctx,
        &action_gate(),
        Ask {
            command: &g.display_target,
            description: &g.description,
            pattern_key: &g.pattern_key,
            pattern_keys: keys,
            session_key: sk,
            is_cli,
            is_gateway,
            is_ask,
            smart: false,
        },
    )
    .await
}

/// Escalate an arbitrary tool call to the human gate (plugin `pre_tool_call` "approve").
pub async fn request_tool_approval(
    ctx: &ToolCtx,
    tool_name: &str,
    reason: &str,
    rule_key: &str,
) -> Map<String, Value> {
    let description = if reason.is_empty() {
        format!("Plugin requires approval for {tool_name}")
    } else {
        reason.to_string()
    };
    let rule_key = if rule_key.is_empty() {
        let h = hermes_core::sha256_hex(description.as_bytes());
        format!("{tool_name}:{}", &h[..12])
    } else {
        rule_key.to_string()
    };
    let subject = format!("Tool '{tool_name}' requires approval ({description})");
    let plugin_deny = |clause: &str| {
        format!(
            "BLOCKED: {subject} but {clause}. Plugin rule '{rule_key}' reserves this action for a human decision, so the block stands. Do not retry it by another route; ask the user how to proceed when they are available."
        )
    };
    let args = GateArgs {
        pattern_key: format!("plugin_rule:{rule_key}"),
        description: description.clone(),
        display_target: format!("<{tool_name}> (plugin approval rule)"),
        subject: subject.clone(),
        noun: "flagged actions".into(),
        advice: "Find an alternative approach that avoids this action.".into(),
        single_query_deny_message: plugin_deny(SINGLE_QUERY_CLAUSE),
        cron_deny_message: plugin_deny(CRON_CLAUSE),
        unattended_deny_message: plugin_deny(&unattended_clause(ctx)),
        autoapprove_log_prefix: format!(
            "plugin-escalated tool call '{tool_name}' in non-interactive non-gateway context"
        ),
        fail_closed_when_no_human: true,
        no_human_block_message: format!(
            "BLOCKED: {subject} but no interactive user or gateway is present to approve it. A plugin flagged this action for human confirmation."
        ),
        pattern_keys: Vec::new(),
    };
    run_approval_gate(ctx, args).await
}
