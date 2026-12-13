//! Persistent session goals — the `/goal` Ralph loop (upstream `hermes_cli/goals.py` +
//! `hermes_cli/goal_command.py`). A goal stays active across turns; after each turn an auxiliary
//! judge (`auxiliary.goal_judge`) decides whether it is done, and the continuation prompt is fed back
//! as a normal user turn. Judge failures fail open (`continue`); the turn budget is the backstop.
//! State lives in `state.db` `state_meta` under `goal:<session_id>` (same JSON as upstream).

use futures::future::BoxFuture;
use hermes_core::now;
use hermes_state::Store;
use hermes_tools::terminal::process::ProcessRegistry;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

pub const DEFAULT_MAX_TURNS: i64 = 20;
pub const DEFAULT_JUDGE_TIMEOUT: f64 = 30.0;
pub const DEFAULT_JUDGE_MAX_TOKENS: i64 = 4096;
const JUDGE_RESPONSE_SNIPPET_CHARS: usize = 4000;
pub const DEFAULT_MAX_CONSECUTIVE_PARSE_FAILURES: i64 = 3;
pub const DEFAULT_MAX_CONSECUTIVE_TRANSPORT_FAILURES: i64 = 5;
pub const DEFAULT_GATE_TIMEOUT_SECONDS: i64 = 300;
pub const DEFAULT_GATE_MAX_RETRIES: i64 = 3;
const MAX_BARRIER_WAIT_S: f64 = 30.0 * 60.0;
const GATE_OUTPUT_TAIL_CHARS: usize = 3000;
const FREEZE_SKIP_DIRS: &[&str] = &["__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"];
const FREEZE_MAX_FILES: usize = 10_000;

pub const CONTINUATION_PROMPT_TEMPLATE: &str = "[Continuing toward your standing goal]\nGoal: {goal}\n\nContinue working toward this goal. Take the next concrete step. If you believe the goal is complete, state so explicitly and stop. If you are blocked and need input from the user, say so clearly and stop.";

pub const CONTINUATION_PROMPT_WITH_CONTRACT_TEMPLATE: &str = "[Continuing toward your standing goal]\nGoal: {goal}\n\nCompletion contract:\n{contract_block}\n\nContinue working toward the outcome above. Take the next concrete step. Stay within the stated boundaries and do not violate the constraints. Before claiming the goal is done, satisfy the Verification criterion and show the concrete evidence (command output, file contents, test result). If you hit the stated stop condition or are otherwise blocked and need user input, say so clearly and stop.";

pub const CONTINUATION_PROMPT_WITH_SUBGOALS_TEMPLATE: &str = "[Continuing toward your standing goal]\nGoal: {goal}\n\nAdditional criteria the user added mid-loop:\n{subgoals_block}\n\nContinue working toward the goal AND all additional criteria. Take the next concrete step. If you believe the goal and every additional criterion are complete, state so explicitly and stop. If you are blocked and need input from the user, say so clearly and stop.";

pub const CONTINUATION_PROMPT_GATE_FAILED_TEMPLATE: &str = "[Continuing toward your standing goal — a quality gate failed]\nGoal: {goal}\n\nThe quality gate command below must pass before this goal can be declared done, and it just failed (attempt {attempt}/{max_retries}):\n  $ {command}\nExit code: {exit_code}\nOutput (tail):\n```\n{output}\n```\n\nFix the underlying problem so this gate passes, then re-run it to confirm. Do not declare the goal complete while any gate fails. If the gate itself is wrong or cannot pass, say so clearly and stop.";

pub const JUDGE_SYSTEM_PROMPT: &str = concat!(
    "You are a strict judge evaluating whether an autonomous agent has achieved a user's stated goal. You receive the goal text, the agent's most recent response, and — when present — a list of background processes the agent has running. Decide one of four verdicts.\n\n",
    "DONE — the goal is fully satisfied:\n- The response explicitly confirms the goal was completed, OR\n- The response clearly shows the final deliverable was produced.\nDONE requires the deliverable to actually exist. If the response only explains why the goal cannot be reached, the verdict is BLOCKED, not DONE.\n\n",
    "BLOCKED — the goal cannot be satisfied as stated:\n- The response explains the goal is genuinely unachievable (impossible, out of scope, no valid path to the deliverable), or refuses to fabricate a deliverable that cannot exist, OR\n- The response explains progress is blocked and the next step needs user input to proceed.\nReturn BLOCKED with the reason describing what is blocking. BLOCKED is a refusal, not a completion — never return BLOCKED for a goal that was achieved.\nWhen the block is an error the agent hit (an HTTP status, an API, sign-in or token failure), quote the error text verbatim in the reason and attribute it only to a provider, service or credential the response itself names. Never infer one the response does not name — an unnamed 401 belongs to the model provider the agent was calling, not to some other service's token.\n\n",
    "WAIT — the goal is NOT done, but the next step is to wait for async work to finish rather than act again. Choose this ONLY when the agent's progress is genuinely gated on something running on its own:\n- A background process listed below is still running AND the response shows the agent is waiting on its result (e.g. a CI poller, build, test run, deploy). If the process has a session id, return it in ``wait_on_session`` — that releases when the process exits OR its watch_patterns trigger fires (use this for a long-lived watcher that signals mid-run and may never exit). Otherwise return its pid in ``wait_on_pid`` (releases on exit only).\n- The agent says it is rate-limited / backing off / must wait a fixed period — return seconds in ``wait_for_seconds``.\n- The agent has delegated subagents still running (stated below as active delegations) and the response says it is waiting on them with nothing else dispatchable — return ``wait_for_seconds`` between 600 and 1800. Their results wake the agent on their own; re-poking it now only produces a status recap.\nPicking WAIT parks the loop without burning a turn; it resumes automatically when the pid exits or the time elapses. Do NOT pick WAIT just because work remains — only when re-poking now would be pure busy-work because the agent can't progress until the async thing finishes.\n\n",
    "CONTINUE — not done, and there is a concrete next step the agent can take right now. This is the default when in doubt.\n\n",
    "Reply ONLY with a single JSON object on one line. Shapes:\n",
    "{\"verdict\": \"done\", \"reason\": \"<one sentence>\"}\n",
    "{\"verdict\": \"blocked\", \"reason\": \"<one sentence>\"}\n",
    "{\"verdict\": \"continue\", \"reason\": \"<one sentence>\"}\n",
    "{\"verdict\": \"wait\", \"wait_on_session\": \"<id>\", \"reason\": \"<one sentence>\"}\n",
    "{\"verdict\": \"wait\", \"wait_on_pid\": <int>, \"reason\": \"<one sentence>\"}\n",
    "{\"verdict\": \"wait\", \"wait_for_seconds\": <int>, \"reason\": \"<one sentence>\"}\n",
    "The legacy shape {\"done\": <true|false>, \"reason\": \"...\"} is still accepted (true=done, false=continue)."
);

const JUDGE_DELEGATIONS_BLOCK_TEMPLATE: &str = "Active delegations: the agent has {count} delegated subagent batch(es) still running; their results are delivered to it automatically when they finish.\n\n";
const JUDGE_BACKGROUND_BLOCK_TEMPLATE: &str = "Background processes the agent currently has running (it may be waiting on one of these):\n{background_lines}\n\n";
pub const JUDGE_USER_PROMPT_TEMPLATE: &str = "Goal:\n{goal}\n\nAgent's most recent response:\n{response}\n\n{background_block}Current time: {current_time}\n\nIs the goal satisfied — done, blocked, continue, or wait?";
pub const JUDGE_USER_PROMPT_WITH_SUBGOALS_TEMPLATE: &str = "Goal:\n{goal}\n\nAdditional criteria the user added mid-loop (all must also be satisfied for the goal to be DONE):\n{subgoals_block}\n\nAgent's most recent response:\n{response}\n\n{background_block}Current time: {current_time}\n\nDecision: For each numbered criterion above, find concrete evidence in the agent's response that the criterion is satisfied. Do not accept generic phrases like 'all requirements met' or 'implying it was done' — require specific evidence (a file contents excerpt, an output line, a command result). If ANY criterion lacks specific evidence in the response, the goal is NOT done — return CONTINUE (or WAIT if blocked on a listed background process).\n\nIs the goal AND every additional criterion satisfied?";
pub const JUDGE_USER_PROMPT_WITH_CONTRACT_TEMPLATE: &str = "Goal:\n{goal}\n\nCompletion contract (the authoritative definition of done):\n{contract_block}\n\nAgent's most recent response:\n{response}\n\n{background_block}Current time: {current_time}\n\nDecision rules:\n- The goal is DONE only when the Verification criterion is satisfied AND the response shows concrete evidence of it (a command result, file contents excerpt, test/benchmark output) — not a claim like 'done' or 'all tests pass' without evidence.\n- If any stated Constraint was violated, the goal is NOT done — CONTINUE.\n- If the response shows the agent is waiting on a listed background process to satisfy the Verification criterion (e.g. CI is the verification and it's still running), return WAIT on that process instead of re-poking — re-poking now would be pure busy-work.\n- If the response explains the work is genuinely unachievable or hits the stated Stop condition and needs user input, the goal is NOT done — return BLOCKED with the reason describing the block.\n- Otherwise the goal is NOT done — CONTINUE.\n\nIs the goal satisfied per its completion contract — done, blocked, continue, or wait?";
pub const DRAFT_CONTRACT_SYSTEM_PROMPT: &str = "You turn a user's plain-language objective into a structured completion contract for an autonomous coding agent. The contract has five fields:\n- outcome: the single end state that must be true when done\n- verification: the specific test / command / artifact that PROVES the outcome (must be concrete and checkable)\n- constraints: what must NOT change or regress\n- boundaries: which files, dirs, tools, or systems are in scope\n- stop_when: the condition under which the agent should stop and ask for human input instead of pushing on\n\nInfer sensible, specific values from the objective and any project context implied by it. Prefer concrete verification (a named test command, a build, a benchmark) over vague phrases. Keep each field to one or two sentences. If a field genuinely cannot be inferred, use an empty string for it.\n\nReply ONLY with a single JSON object on one line:\n{\"outcome\": \"...\", \"verification\": \"...\", \"constraints\": \"...\", \"boundaries\": \"...\", \"stop_when\": \"...\"}";

pub const GOAL_ALREADY_SEEN_KICK: &str =
    "[Goal set] Continue with the goal you were just given; there is no need to re-read it.";
const GOAL_REPASTE_MIN_CHARS: usize = 400;
const GOAL_REPASTE_MIN_SHARE: f64 = 0.8;

const JUDGE_CONFIG_HINT: &str = "~/.hermes/config.yaml:\n  auxiliary:\n    goal_judge:\n      provider: {provider}\n      model: {model}\nThen /goal resume to continue.";

fn fill(t: &str, vars: &[(&str, &str)]) -> String {
    let mut s = t.to_string();
    for (k, v) in vars {
        s = s.replace(&format!("{{{k}}}"), v);
    }
    s
}

/// `_truncate`.
fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        format!(
            "{}… [truncated]",
            text.chars().take(limit).collect::<String>()
        )
    }
}

// ── contract ──────────────────────────────────────────────────────────────────────────────

const CONTRACT_FIELDS: [&str; 5] = [
    "outcome",
    "verification",
    "constraints",
    "boundaries",
    "stop_when",
];

fn contract_label(f: &str) -> &'static str {
    match f {
        "outcome" => "Outcome",
        "verification" => "Verification",
        "constraints" => "Constraints",
        "boundaries" => "Boundaries",
        _ => "Stop when blocked",
    }
}

fn contract_alias(prefix: &str) -> Option<&'static str> {
    Some(match prefix {
        "outcome" | "goal" | "done" | "done when" => "outcome",
        "verification" | "verify" | "verified by" | "evidence" | "proof" => "verification",
        "constraints" | "constraint" | "preserve" | "must not" | "do not change" => "constraints",
        "boundaries" | "boundary" | "scope" | "allowed" | "files" => "boundaries",
        "stop when" | "stop_when" | "blocked" | "stop if blocked" | "give up when" => "stop_when",
        _ => return None,
    })
}

/// Optional structured completion contract (`GoalContract`); empty fields are omitted everywhere.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GoalContract {
    pub fields: [String; 5],
}

impl GoalContract {
    pub fn is_empty(&self) -> bool {
        self.fields.iter().all(|f| f.trim().is_empty())
    }
    fn to_value(&self) -> Value {
        Value::Object(
            CONTRACT_FIELDS
                .iter()
                .zip(&self.fields)
                .map(|(k, v)| (k.to_string(), Value::String(v.clone())))
                .collect(),
        )
    }
    pub fn from_value(v: Option<&Value>) -> Self {
        let mut c = GoalContract::default();
        if let Some(Value::Object(m)) = v {
            for (i, f) in CONTRACT_FIELDS.iter().enumerate() {
                c.fields[i] = m
                    .get(*f)
                    .map(value_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
            }
        }
        c
    }
    /// `render_block`: non-empty fields as `- Label: value` lines.
    pub fn render_block(&self) -> String {
        CONTRACT_FIELDS
            .iter()
            .zip(&self.fields)
            .filter(|(_, v)| !v.trim().is_empty())
            .map(|(k, v)| format!("- {}: {}", contract_label(k), v.trim()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// `str(data.get(k) or "")`.
fn value_str(v: &Value) -> String {
    match v {
        Value::Null | Value::Bool(false) => String::new(),
        Value::String(s) => s.clone(),
        other => hermes_core::pyjson::py_str(other),
    }
}

/// `parse_contract`: headline + contract from inline `field: value` lines.
pub fn parse_contract(text: &str) -> (String, GoalContract) {
    let mut headline: Vec<&str> = Vec::new();
    let mut fields: [Vec<String>; 5] = Default::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((prefix, value)) = line.split_once(':')
            && let Some(key) = contract_alias(&prefix.trim().to_lowercase())
            && !value.trim().is_empty()
        {
            let i = CONTRACT_FIELDS.iter().position(|f| *f == key).unwrap_or(0);
            fields[i].push(value.trim().to_string());
            continue;
        }
        headline.push(line);
    }
    let mut c = GoalContract::default();
    for (i, v) in fields.iter().enumerate() {
        c.fields[i] = v.join(" ").trim().to_string();
    }
    (headline.join(" ").trim().to_string(), c)
}

fn render_extra_criteria(subgoals: &[String]) -> String {
    subgoals
        .iter()
        .enumerate()
        .map(|(i, t)| format!("- Extra criterion {}: {t}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `- 1. <text>` lines.
fn numbered(items: &[String]) -> String {
    items
        .iter()
        .enumerate()
        .map(|(i, t)| format!("- {}. {t}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

// ── gates ─────────────────────────────────────────────────────────────────────────────────

/// A deterministic shell command that must pass before the goal can be done (`GoalGate`).
#[derive(Clone, Debug, PartialEq)]
pub struct GoalGate {
    pub command: String,
    pub timeout_seconds: i64,
    pub max_retries: i64,
    pub attempts: i64,
    pub last_exit_code: Option<i64>,
    pub last_output_tail: String,
    /// Path → digest taken when the gate was added.
    pub frozen: Vec<(String, String)>,
}

impl GoalGate {
    fn to_value(&self) -> Value {
        json!({"command": self.command, "timeout_seconds": self.timeout_seconds,
            "max_retries": self.max_retries, "attempts": self.attempts,
            "last_exit_code": self.last_exit_code, "last_output_tail": self.last_output_tail,
            "frozen": self.frozen.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect::<Map<_, _>>()})
    }
    fn from_value(v: &Map<String, Value>) -> Self {
        let int = |k: &str, d: i64| {
            v.get(k)
                .and_then(Value::as_i64)
                .filter(|n| *n != 0)
                .unwrap_or(d)
        };
        GoalGate {
            command: v.get("command").map(value_str).unwrap_or_default(),
            timeout_seconds: int("timeout_seconds", DEFAULT_GATE_TIMEOUT_SECONDS),
            max_retries: int("max_retries", DEFAULT_GATE_MAX_RETRIES),
            attempts: int("attempts", 0),
            last_exit_code: v.get("last_exit_code").and_then(Value::as_i64),
            last_output_tail: v.get("last_output_tail").map(value_str).unwrap_or_default(),
            frozen: v
                .get("frozen")
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, d)| (k.clone(), value_str(d))).collect())
                .unwrap_or_default(),
        }
    }
    /// `changed_frozen_paths`.
    pub fn changed_frozen_paths(&self, cwd: Option<&Path>) -> Vec<String> {
        self.frozen
            .iter()
            .filter(|(p, d)| freeze_digest(p, cwd, false).ok().as_deref() != Some(d.as_str()))
            .map(|(p, _)| p.clone())
            .collect()
    }
}

fn file_sha256(p: &Path) -> Result<String, String> {
    let md = std::fs::symlink_metadata(p).map_err(|e| e.to_string())?;
    if !md.is_file() {
        return Err(format!("{} is no longer a regular file", p.display()));
    }
    let bytes = std::fs::read(p).map_err(|e| e.to_string())?;
    Ok(hermes_core::sha256_hex(&bytes))
}

/// `freeze_digest`: SHA-256 of a file, or of every entry under a directory.
pub fn freeze_digest(path: &str, cwd: Option<&Path>, adding: bool) -> Result<String, String> {
    let base = cwd
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let root = hermes_tools::files::safety::resolve_lenient(
        &base.join(hermes_tools::terminal::env::expand_tilde(path)),
    );
    if root.is_file() {
        return file_sha256(&root);
    }
    if !root.is_dir() {
        return Err(format!("no such file or directory: {path}"));
    }
    let mut h = Sha256::new();
    let mut stack = vec![root.clone()];
    let mut count = 0usize;
    while let Some(cur) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&cur)
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let rel = p
                .strip_prefix(&root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            count += 1;
            if count > FREEZE_MAX_FILES {
                return Err(format!(
                    "{path} holds more than {FREEZE_MAX_FILES} entries; freeze a narrower path"
                ));
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if adding && name == ".git" {
                return Err(format!(
                    "{path} contains a repository ({rel}); freeze the test files, not the repo"
                ));
            }
            let ft = e.file_type().map_err(|e| e.to_string())?;
            let (kind, value) = if ft.is_symlink() {
                if adding {
                    return Err(format!(
                        "{path} contains a symlink ({rel}); freeze the path it points to instead"
                    ));
                }
                (
                    "link",
                    std::fs::read_link(&p)
                        .map(|t| t.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            } else if ft.is_dir() {
                if FREEZE_SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                stack.push(p.clone());
                ("dir", String::new())
            } else if ft.is_file() {
                ("file", file_sha256(&p)?)
            } else {
                ("special", String::new())
            };
            h.update(format!("{kind}\0{rel}\0{value}\n").as_bytes());
        }
    }
    Ok(hermes_core::hex(&h.finalize()))
}

/// `run_gate`: `(passed, exit_code, output_tail)`; a timeout kills the process and is exit -1.
pub async fn run_gate(gate: &GoalGate, cwd: Option<&Path>) -> (bool, i64, String) {
    // `subprocess.run(shell=True)`: `sh -c <cmd>`; on Windows `%COMSPEC% /c "<cmd>"` verbatim
    // (cmd.exe does not understand the `\"` escapes of the default argument quoting).
    #[cfg(windows)]
    let mut cmd = {
        let mut c = tokio::process::Command::new(
            std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into()),
        );
        c.raw_arg(format!("/c \"{}\"", gate.command));
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(&gate.command);
        c
    };
    if let Some(c) = cwd {
        cmd.current_dir(c);
    }
    let cache = (!gate.frozen.is_empty()).then(|| {
        std::env::temp_dir().join(format!(
            "goal-gate-pycache-{}",
            uuid::Uuid::new_v4().simple()
        ))
    });
    if let Some(c) = &cache {
        let _ = std::fs::create_dir_all(c);
        cmd.env("PYTHONPYCACHEPREFIX", c);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let tail = |s: String| {
        let n = s.chars().count();
        s.chars()
            .skip(n.saturating_sub(GATE_OUTPUT_TAIL_CHARS))
            .collect::<String>()
    };
    let out = match cmd.spawn() {
        Err(e) => (false, -1, format!("[gate could not run: OSError: {e}]")),
        Ok(child) => {
            let secs = gate.timeout_seconds.max(1) as u64;
            match tokio::time::timeout(Duration::from_secs(secs), child.wait_with_output()).await {
                Ok(Ok(o)) => {
                    // `text=True`: universal newlines (`\r\n` and `\r` read as `\n`, e.g. cmd.exe).
                    let text = |b: &[u8]| {
                        String::from_utf8_lossy(b)
                            .replace("\r\n", "\n")
                            .replace('\r', "\n")
                    };
                    let mut combined = text(&o.stdout);
                    let err = text(&o.stderr);
                    if !err.is_empty() {
                        combined.push('\n');
                        combined.push_str(&err);
                    }
                    let code = o.status.code().map_or(-1, i64::from);
                    (o.status.success(), code, tail(combined))
                }
                Ok(Err(e)) => (false, -1, format!("[gate could not run: OSError: {e}]")),
                Err(_) => (
                    false,
                    -1,
                    tail(format!(
                        "\n[gate timed out after {}s]",
                        gate.timeout_seconds
                    )),
                ),
            }
        }
    };
    if let Some(c) = cache {
        let _ = std::fs::remove_dir_all(c);
    }
    out
}

// ── state ─────────────────────────────────────────────────────────────────────────────────

/// Serializable goal state stored per session (`GoalState`).
#[derive(Clone, Debug, PartialEq)]
pub struct GoalState {
    pub goal: String,
    pub status: String,
    pub turns_used: i64,
    pub max_turns: i64,
    pub created_at: f64,
    pub last_turn_at: f64,
    pub last_verdict: Option<String>,
    pub last_reason: Option<String>,
    pub paused_reason: Option<String>,
    pub consecutive_parse_failures: i64,
    pub consecutive_transport_failures: i64,
    pub subgoals: Vec<String>,
    pub waiting_on_pid: Option<i64>,
    pub waiting_on_session: Option<String>,
    pub waiting_until: f64,
    pub waiting_on_delegations: i64,
    pub waiting_reason: Option<String>,
    pub waiting_since: f64,
    pub contract: GoalContract,
    pub gates: Vec<GoalGate>,
}

impl GoalState {
    fn new(goal: String, max_turns: i64, contract: GoalContract) -> Self {
        GoalState {
            goal,
            status: "active".into(),
            turns_used: 0,
            max_turns,
            created_at: now(),
            last_turn_at: 0.0,
            last_verdict: None,
            last_reason: None,
            paused_reason: None,
            consecutive_parse_failures: 0,
            consecutive_transport_failures: 0,
            subgoals: Vec::new(),
            waiting_on_pid: None,
            waiting_on_session: None,
            waiting_until: 0.0,
            waiting_on_delegations: 0,
            waiting_reason: None,
            waiting_since: 0.0,
            contract,
            gates: Vec::new(),
        }
    }

    /// `to_json` (`json.dumps(asdict(self))` field order).
    pub fn to_json(&self) -> String {
        let v = json!({
            "goal": self.goal, "status": self.status, "turns_used": self.turns_used,
            "max_turns": self.max_turns, "created_at": self.created_at,
            "last_turn_at": self.last_turn_at, "last_verdict": self.last_verdict,
            "last_reason": self.last_reason, "paused_reason": self.paused_reason,
            "consecutive_parse_failures": self.consecutive_parse_failures,
            "consecutive_transport_failures": self.consecutive_transport_failures,
            "subgoals": self.subgoals, "waiting_on_pid": self.waiting_on_pid,
            "waiting_on_session": self.waiting_on_session, "waiting_until": self.waiting_until,
            "waiting_on_delegations": self.waiting_on_delegations,
            "waiting_reason": self.waiting_reason, "waiting_since": self.waiting_since,
            "contract": self.contract.to_value(),
            "gates": self.gates.iter().map(GoalGate::to_value).collect::<Vec<_>>(),
        });
        hermes_core::pyjson::dumps(&v, hermes_core::pyjson::Style::DEFAULT)
    }

    /// `from_json`.
    pub fn from_json(raw: &str) -> Option<Self> {
        let d: Map<String, Value> = serde_json::from_str(raw).ok()?;
        let int = |k: &str| d.get(k).and_then(Value::as_f64).unwrap_or(0.0) as i64;
        let float = |k: &str| d.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        let opt = |k: &str| d.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(GoalState {
            goal: opt("goal").unwrap_or_default(),
            status: opt("status").unwrap_or_else(|| "active".into()),
            turns_used: int("turns_used"),
            max_turns: Some(int("max_turns"))
                .filter(|n| *n != 0)
                .unwrap_or(DEFAULT_MAX_TURNS),
            created_at: float("created_at"),
            last_turn_at: float("last_turn_at"),
            last_verdict: opt("last_verdict"),
            last_reason: opt("last_reason"),
            paused_reason: opt("paused_reason"),
            consecutive_parse_failures: int("consecutive_parse_failures"),
            consecutive_transport_failures: int("consecutive_transport_failures"),
            subgoals: d
                .get("subgoals")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|s| value_str(s).trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            waiting_on_pid: d
                .get("waiting_on_pid")
                .and_then(Value::as_i64)
                .filter(|p| *p != 0),
            waiting_on_session: opt("waiting_on_session").filter(|s| !s.is_empty()),
            waiting_until: float("waiting_until"),
            waiting_on_delegations: int("waiting_on_delegations"),
            waiting_reason: opt("waiting_reason"),
            waiting_since: float("waiting_since"),
            contract: GoalContract::from_value(d.get("contract")),
            gates: d
                .get("gates")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_object)
                        .filter(|g| {
                            !g.get("command")
                                .map(value_str)
                                .unwrap_or_default()
                                .trim()
                                .is_empty()
                        })
                        .map(GoalGate::from_value)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub fn has_contract(&self) -> bool {
        !self.contract.is_empty()
    }

    pub fn render_subgoals_block(&self) -> String {
        numbered(&self.subgoals)
    }

    pub fn clear_wait(&mut self) {
        self.waiting_on_pid = None;
        self.waiting_on_session = None;
        self.waiting_until = 0.0;
        self.waiting_on_delegations = 0;
        self.waiting_reason = None;
        self.waiting_since = 0.0;
    }
}

fn meta_key(session_id: &str) -> String {
    format!("goal:{session_id}")
}

/// `load_goal`.
pub fn load_goal(store: &Store, session_id: &str) -> Option<GoalState> {
    if session_id.is_empty() {
        return None;
    }
    let raw = store.get_meta(&meta_key(session_id)).ok().flatten()?;
    let s = GoalState::from_json(&raw);
    if s.is_none() {
        tracing::warn!("GoalManager: could not parse stored goal for {session_id}");
    }
    s
}

/// `save_goal`.
pub fn save_goal(store: &Store, session_id: &str, state: &GoalState) {
    if session_id.is_empty() {
        return;
    }
    if let Err(e) = store.set_meta(&meta_key(session_id), &state.to_json()) {
        tracing::debug!("GoalManager: set_meta failed: {e}");
    }
}

/// `migrate_goal_to_session`: carry a goal across a compression rotation (old row → `cleared`).
pub fn migrate_goal_to_session(store: &Store, old: &str, new: &str) -> bool {
    if old.is_empty() || new.is_empty() || old == new {
        return false;
    }
    let Some(mut state) = load_goal(store, old).filter(|s| s.status != "cleared") else {
        return false;
    };
    if load_goal(store, new).is_some() {
        return false;
    }
    save_goal(store, new, &state);
    state.status = "cleared".into();
    save_goal(store, old, &state);
    true
}

// ── judge ─────────────────────────────────────────────────────────────────────────────────

/// The goal judge: `(system_prompt, user_prompt)` → reply text; `Err` is a transport failure.
pub type JudgeFn =
    Arc<dyn Fn(String, String) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// `auxiliary.goal_judge.<key>` when positive, else `default`.
fn judge_setting(config: &hermes_core::Config, key: &str, default: f64) -> f64 {
    let v = match config.get(&format!("auxiliary.goal_judge.{key}")) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    v.filter(|x| *x > 0.0).unwrap_or(default)
}

/// The production judge: `call_llm(task="goal_judge", temperature=0, …)` routed like every
/// auxiliary task, with the profile's main model as the `auto` fallback.
pub fn aux_judge(config: Arc<hermes_core::Config>, home: PathBuf) -> JudgeFn {
    Arc::new(move |system: String, user: String| {
        let (config, home) = (config.clone(), home.clone());
        Box::pin(async move {
            let secrets = crate::runtime::Secrets::load(&home);
            let main =
                crate::runtime::ProviderRuntime::resolve(&config, &secrets, &home, None, None)
                    .ok()
                    .map(|(p, _)| p.active.runtime);
            let messages = [("system", system), ("user", user)]
                .into_iter()
                .filter_map(|(r, c)| serde_json::from_value(json!({"role": r, "content": c})).ok())
                .collect();
            let req = hermes_llm::auxiliary::AuxRequest {
                messages,
                temperature: Some(0.0),
                max_tokens: Some(judge_setting(
                    &config,
                    "max_tokens",
                    DEFAULT_JUDGE_MAX_TOKENS as f64,
                ) as u64),
                timeout: Some(judge_setting(&config, "timeout", DEFAULT_JUDGE_TIMEOUT)),
                ..Default::default()
            };
            crate::runtime::aux_call(
                &config,
                &secrets,
                &home.display().to_string(),
                "goal_judge",
                &Default::default(),
                main.as_ref(),
                &req,
            )
            .await
            .map(|r| {
                r.message
                    .content
                    .as_ref()
                    .map(content_text)
                    .unwrap_or_default()
            })
            .map_err(|e| e.to_string())
        })
    })
}

fn content_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

static JSON_OBJECT_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?s)\{.*?\}").unwrap());

/// `_extract_json_object`.
pub fn extract_json_object(raw: &str) -> Option<Map<String, Value>> {
    let mut text = raw.trim().to_string();
    if text.is_empty() {
        return None;
    }
    if text.starts_with("```") {
        text = text.trim_matches('`').to_string();
        if let Some(nl) = text.find('\n') {
            text = text[nl + 1..].to_string();
        }
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => Some(m),
        Ok(_) => None,
        Err(_) => match serde_json::from_str::<Value>(JSON_OBJECT_RE.find(&text)?.as_str()) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        },
    }
}

/// A judge `wait` target.
#[derive(Clone, Debug, PartialEq)]
pub enum WaitDirective {
    Session(String),
    Pid(i64),
    Seconds(i64),
}

/// `_parse_judge_response`: `(verdict, reason, parse_failed, wait_directive)`.
pub fn parse_judge_response(raw: &str) -> (String, String, bool, Option<WaitDirective>) {
    if raw.is_empty() {
        return (
            "continue".into(),
            "judge returned empty response".into(),
            true,
            None,
        );
    }
    let Some(d) = extract_json_object(raw) else {
        return (
            "continue".into(),
            format!(
                "judge reply was not JSON: {}",
                hermes_core::pyjson::py_repr_str(&truncate(raw, 200))
            ),
            true,
            None,
        );
    };
    let reason = d
        .get("reason")
        .map(value_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let reason = if reason.is_empty() {
        "no reason provided".to_string()
    } else {
        reason
    };
    let mut verdict = match d.get("verdict") {
        Some(Value::String(v)) => v.trim().to_lowercase(),
        _ => {
            let done = match d.get("done") {
                Some(Value::String(s)) => {
                    matches!(
                        s.trim().to_lowercase().as_str(),
                        "true" | "yes" | "1" | "done"
                    )
                }
                Some(v) => hermes_core::config::truthy(v),
                None => false,
            };
            if done { "done" } else { "continue" }.into()
        }
    };
    if !["done", "blocked", "continue", "wait"].contains(&verdict.as_str()) {
        verdict = "continue".into();
    }
    if verdict != "wait" {
        return (verdict, reason, false, None);
    }
    let first_int = |keys: &[&str]| {
        keys.iter().find_map(|k| {
            let v = d.get(*k).filter(|v| !v.is_null())?;
            let n = match v {
                Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                Value::String(s) => s.trim().parse().ok(),
                Value::Bool(b) => Some(i64::from(*b)),
                _ => None,
            }?;
            (n > 0).then_some(n)
        })
    };
    let sess = ["wait_on_session", "session_id", "wait_session"]
        .iter()
        .find_map(|k| {
            d.get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        });
    if let Some(s) = sess {
        return (
            "wait".into(),
            reason,
            false,
            Some(WaitDirective::Session(s.trim().to_string())),
        );
    }
    if let Some(p) = first_int(&["wait_on_pid", "pid", "wait_pid"]) {
        return ("wait".into(), reason, false, Some(WaitDirective::Pid(p)));
    }
    if let Some(s) = first_int(&["wait_for_seconds", "seconds", "wait_seconds"]) {
        return (
            "wait".into(),
            reason,
            false,
            Some(WaitDirective::Seconds(s)),
        );
    }
    (
        "continue".into(),
        format!("{reason} (wait verdict had no target — continuing)"),
        false,
        None,
    )
}

/// `_render_background_block`.
fn render_background_block(procs: &[Value]) -> String {
    let lines: Vec<String> = procs
        .iter()
        .filter(|p| p["status"] != "exited" && p["pid"].as_i64().is_some_and(|x| x != 0))
        .map(|p| {
            let cmd = truncate(
                p["command"]
                    .as_str()
                    .unwrap_or("")
                    .replace('\n', " ")
                    .trim(),
                120,
            );
            let tail = truncate(
                p["output_preview"]
                    .as_str()
                    .unwrap_or("")
                    .replace('\n', " ")
                    .trim(),
                120,
            );
            let mut line = format!("- pid {}", p["pid"]);
            if let Some(s) = p["session_id"].as_str().filter(|s| !s.is_empty()) {
                line += &format!(" / session {s}");
            }
            line += &format!(": {cmd}");
            if let Some(u) = p.get("uptime_seconds").filter(|v| !v.is_null()) {
                line += &format!(" (running {u}s)");
            }
            if let Some(w) = p
                .get("watch_patterns")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let list = w
                    .iter()
                    .map(|x| hermes_core::pyjson::py_repr_str(x.as_str().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join(", ");
                let hit = if p["watch_hit"] == true {
                    " [already matched]"
                } else {
                    ""
                };
                line += &format!(" | watch_patterns=[{list}]{hit}");
            } else if p["notify_on_complete"] == true {
                line += " | notify_on_complete";
            }
            if !tail.is_empty() {
                line += &format!(" | recent output: {tail}");
            }
            line
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    fill(
        JUDGE_BACKGROUND_BLOCK_TEMPLATE,
        &[("background_lines", &lines.join("\n"))],
    )
}

/// One judge decision.
pub struct JudgeVerdict {
    pub verdict: String,
    pub reason: String,
    pub parse_failed: bool,
    pub wait: Option<WaitDirective>,
    pub transport_failed: bool,
}

/// `judge_goal`.
pub async fn judge_goal(
    judge: &JudgeFn,
    goal: &str,
    last_response: &str,
    subgoals: &[String],
    background: &[Value],
    contract: Option<&GoalContract>,
    active_delegations: i64,
) -> JudgeVerdict {
    let v = |verdict: &str, reason: String, transport: bool| JudgeVerdict {
        verdict: verdict.into(),
        reason,
        parse_failed: false,
        wait: None,
        transport_failed: transport,
    };
    if goal.trim().is_empty() {
        return v("skipped", "empty goal".into(), false);
    }
    if last_response.trim().is_empty() {
        return v(
            "continue",
            "empty response (nothing to evaluate)".into(),
            false,
        );
    }
    let subs: Vec<String> = subgoals
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut background_block = render_background_block(background);
    if active_delegations > 0 {
        background_block += &fill(
            JUDGE_DELEGATIONS_BLOCK_TEMPLATE,
            &[("count", &active_delegations.to_string())],
        );
    }
    let goal_t = truncate(goal, 2000);
    let response = truncate(last_response, JUDGE_RESPONSE_SNIPPET_CHARS);
    let current_time = chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S %Z")
        .to_string();
    let common = [
        ("goal", goal_t.as_str()),
        ("response", response.as_str()),
        ("background_block", background_block.as_str()),
        ("current_time", current_time.as_str()),
    ];
    let prompt = match contract.filter(|c| !c.is_empty()) {
        Some(c) => {
            let mut block = c.render_block();
            if !subs.is_empty() {
                block = format!("{block}\n{}", render_extra_criteria(&subs));
            }
            let block = truncate(&block, 2500);
            let mut vars = common.to_vec();
            vars.push(("contract_block", &block));
            fill(JUDGE_USER_PROMPT_WITH_CONTRACT_TEMPLATE, &vars)
        }
        None if !subs.is_empty() => {
            let block = truncate(&numbered(&subs), 2000);
            let mut vars = common.to_vec();
            vars.push(("subgoals_block", &block));
            fill(JUDGE_USER_PROMPT_WITH_SUBGOALS_TEMPLATE, &vars)
        }
        None => fill(JUDGE_USER_PROMPT_TEMPLATE, &common),
    };
    match judge(JUDGE_SYSTEM_PROMPT.to_string(), prompt).await {
        Err(e) => {
            tracing::info!("goal judge: API call failed ({e}) — falling through to continue");
            let kind = e.split(':').next().unwrap_or("Error").trim().to_string();
            v("continue", format!("judge error: {kind}"), true)
        }
        Ok(raw) => {
            let (verdict, reason, parse_failed, wait) = parse_judge_response(&raw);
            JudgeVerdict {
                verdict,
                reason,
                parse_failed,
                wait,
                transport_failed: false,
            }
        }
    }
}

/// `draft_contract` (`/goal draft`): None when unavailable or unparseable.
pub async fn draft_contract(judge: &JudgeFn, objective: &str) -> Option<GoalContract> {
    let objective = objective.trim();
    if objective.is_empty() {
        return None;
    }
    let raw = judge(
        DRAFT_CONTRACT_SYSTEM_PROMPT.to_string(),
        format!("Objective:\n{}", truncate(objective, 4000)),
    )
    .await
    .ok()?;
    let c = GoalContract::from_value(Some(&Value::Object(extract_json_object(&raw)?)));
    (!c.is_empty()).then_some(c)
}

/// `goal_kick_prompt`: the goal text, or the already-seen pointer when it repeats the last message.
pub fn goal_kick_prompt(goal: &str, last_user_message: &Value) -> String {
    let content = match last_user_message {
        Value::Array(parts) => parts
            .iter()
            .map(|b| b.get("text").map(value_str).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" "),
        other => value_str(other),
    };
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let (g, l) = (norm(goal), norm(&content));
    let (gl, ll) = (g.chars().count(), l.chars().count());
    if gl >= GOAL_REPASTE_MIN_CHARS
        && l.contains(&g)
        && gl as f64 >= GOAL_REPASTE_MIN_SHARE * ll as f64
    {
        return GOAL_ALREADY_SEEN_KICK.into();
    }
    goal.into()
}

/// `last_user_message_from_db`: newest user content of the stored session, `""` on any error.
pub fn last_user_message_from_db(store: &Store, session_id: &str) -> Value {
    store
        .get_messages(
            session_id,
            &hermes_state::GetMessages {
                limit: Some(20),
                latest: true,
                ..Default::default()
            },
        )
        .ok()
        .and_then(|rows| {
            rows.into_iter()
                .rev()
                .find(|r| r.get("role").and_then(Value::as_str) == Some("user"))
                .and_then(|r| r.get("content").cloned())
        })
        .unwrap_or_else(|| Value::String(String::new()))
}

// ── manager ───────────────────────────────────────────────────────────────────────────────

/// What a goal manager reads besides its row: the judge, the process registry (wait barriers and
/// the judge's background block) and the gate workspace.
#[derive(Clone)]
pub struct GoalEnv {
    pub judge: JudgeFn,
    pub processes: Option<Arc<ProcessRegistry>>,
    pub cwd: Option<PathBuf>,
}

impl GoalEnv {
    /// `_session_waiting`: the registry session runs and its trigger has not fired.
    fn session_waiting(&self, sid: &str) -> bool {
        self.processes.as_ref().is_some_and(|p| {
            p.list(None).iter().any(|s| {
                s["session_id"] == sid && s["status"] != "exited" && s["watch_hit"] != true
            })
        })
    }

    /// `gather_background_processes(owner_task_id=…)`: running processes this session spawned.
    pub fn background(&self, owner: &str) -> Vec<Value> {
        self.processes
            .as_ref()
            .map(|p| {
                p.list(None)
                    .into_iter()
                    .filter(|s| s["status"] != "exited")
                    .filter(|s| owner.is_empty() || s["owner_task_id"] == owner)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// One `evaluate_after_turn` decision.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub status: Option<String>,
    pub should_continue: bool,
    pub continuation_prompt: Option<String>,
    pub verdict: String,
    pub reason: String,
    pub message: String,
}

fn decision(
    status: Option<&str>,
    should_continue: bool,
    prompt: Option<String>,
    verdict: &str,
    reason: &str,
    message: String,
) -> Decision {
    Decision {
        status: status.map(str::to_owned),
        should_continue,
        continuation_prompt: prompt,
        verdict: verdict.into(),
        reason: reason.into(),
        message,
    }
}

/// Per-session goal state + continuation decisions (`GoalManager`).
pub struct GoalManager {
    store: Arc<Store>,
    pub session_id: String,
    default_max_turns: i64,
    state: Option<GoalState>,
    env: GoalEnv,
}

pub(crate) fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n != 1 { "s" } else { "" })
}

impl GoalManager {
    pub fn new(store: Arc<Store>, session_id: &str, default_max_turns: i64, env: GoalEnv) -> Self {
        let state = load_goal(&store, session_id);
        GoalManager {
            store,
            session_id: session_id.into(),
            default_max_turns: if default_max_turns > 0 {
                default_max_turns
            } else {
                DEFAULT_MAX_TURNS
            },
            state,
            env,
        }
    }

    pub fn state(&self) -> Option<&GoalState> {
        self.state.as_ref()
    }
    pub fn is_active(&self) -> bool {
        self.state.as_ref().is_some_and(|s| s.status == "active")
    }
    pub fn has_goal(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.status == "active" || s.status == "paused")
    }
    pub fn has_contract(&self) -> bool {
        self.state.as_ref().is_some_and(GoalState::has_contract)
    }

    /// `status_line`.
    pub fn status_line(&self) -> String {
        let Some(s) = self.state.as_ref().filter(|s| s.status != "cleared") else {
            return "No active goal. Set one with /goal <text>.".into();
        };
        let mut meta = format!("{}/{} turns", s.turns_used, s.max_turns);
        if !s.subgoals.is_empty() {
            meta += &format!(", {}", plural(s.subgoals.len(), "subgoal"));
        }
        if s.has_contract() {
            meta += ", contract";
        }
        if !s.gates.is_empty() {
            meta += &format!(", {}", plural(s.gates.len(), "gate"));
        }
        match s.status.as_str() {
            "active" => {
                if let Some(ws) = s
                    .waiting_on_session
                    .as_deref()
                    .filter(|w| self.env.session_waiting(w))
                {
                    let r = s.waiting_reason.clone().unwrap_or(format!("session {ws}"));
                    return format!("⏳ Goal (parked on {r}, {meta}): {}", s.goal);
                }
                if let Some(pid) = s.waiting_on_pid.filter(|p| hermes_core::pid_alive(*p)) {
                    let r = s.waiting_reason.clone().unwrap_or(format!("pid {pid}"));
                    return format!("⏳ Goal (parked on {r}, {meta}): {}", s.goal);
                }
                if s.waiting_until != 0.0 && now() < s.waiting_until {
                    let remaining = (s.waiting_until - now()) as i64;
                    let wr = s.waiting_reason.clone().unwrap_or(format!("{remaining}s"));
                    return format!("⏳ Goal (parked {remaining}s — {wr}, {meta}): {}", s.goal);
                }
                format!("⊙ Goal (active, {meta}): {}", s.goal)
            }
            "paused" => {
                let extra = s
                    .paused_reason
                    .as_deref()
                    .filter(|r| !r.is_empty())
                    .map(|r| format!(" — {r}"))
                    .unwrap_or_default();
                format!("⏸ Goal (paused, {meta}{extra}): {}", s.goal)
            }
            "done" => format!("✓ Goal done ({meta}): {}", s.goal),
            other => format!("Goal ({other}, {meta}): {}", s.goal),
        }
    }

    fn save(&self) {
        if let Some(s) = &self.state {
            save_goal(&self.store, &self.session_id, s);
        }
    }

    fn require_goal(&mut self) -> Result<&mut GoalState, String> {
        if !self.has_goal() {
            return Err("no active goal".into());
        }
        Ok(self.state.as_mut().expect("goal"))
    }

    fn require_active(&mut self) -> Result<&mut GoalState, String> {
        if !self.is_active() {
            return Err("no active goal to park".into());
        }
        Ok(self.state.as_mut().expect("goal"))
    }

    fn pause_decision(
        &mut self,
        paused_reason: String,
        verdict: &str,
        reason: &str,
        message: String,
    ) -> Decision {
        if let Some(s) = self.state.as_mut() {
            s.status = "paused".into();
            s.paused_reason = Some(paused_reason);
        }
        self.save();
        decision(Some("paused"), false, None, verdict, reason, message)
    }

    /// `set`.
    pub fn set(
        &mut self,
        goal: &str,
        max_turns: Option<i64>,
        contract: Option<GoalContract>,
    ) -> Result<&GoalState, String> {
        let goal = goal.trim();
        if goal.is_empty() {
            return Err("goal text is empty".into());
        }
        self.state = Some(GoalState::new(
            goal.into(),
            max_turns
                .filter(|n| *n > 0)
                .unwrap_or(self.default_max_turns),
            contract.unwrap_or_default(),
        ));
        self.save();
        Ok(self.state.as_ref().expect("goal"))
    }

    pub fn pause(&mut self, reason: &str) -> Option<&GoalState> {
        let s = self.state.as_mut()?;
        s.status = "paused".into();
        s.paused_reason = Some(reason.into());
        s.clear_wait();
        self.save();
        self.state.as_ref()
    }

    pub fn resume(&mut self, reset_budget: bool) -> Option<&GoalState> {
        let s = self.state.as_mut()?;
        s.status = "active".into();
        s.paused_reason = None;
        s.clear_wait();
        if reset_budget {
            s.turns_used = 0;
        }
        self.save();
        self.state.as_ref()
    }

    pub fn clear(&mut self) {
        if let Some(s) = self.state.as_mut() {
            s.status = "cleared".into();
            self.save();
            self.state = None;
        }
    }

    pub fn add_subgoal(&mut self, text: &str) -> Result<String, String> {
        let text = text.trim().to_string();
        let s = self.require_goal()?;
        if text.is_empty() {
            return Err("subgoal text is empty".into());
        }
        s.subgoals.push(text.clone());
        self.save();
        Ok(text)
    }

    fn pop_index(len: usize, idx: i64) -> Result<usize, String> {
        let i = idx - 1;
        if i < 0 || i as usize >= len {
            return Err(format!("index out of range (1..{len})"));
        }
        Ok(i as usize)
    }

    pub fn remove_subgoal(&mut self, idx: i64) -> Result<String, String> {
        let s = self.require_goal()?;
        let i = Self::pop_index(s.subgoals.len(), idx)?;
        let removed = s.subgoals.remove(i);
        self.save();
        Ok(removed)
    }

    pub fn clear_subgoals(&mut self) -> Result<usize, String> {
        let s = self.require_goal()?;
        let n = std::mem::take(&mut s.subgoals).len();
        self.save();
        Ok(n)
    }

    pub fn render_subgoals(&self) -> String {
        match &self.state {
            None => "(no active goal)".into(),
            Some(s) if s.subgoals.is_empty() => {
                "(no subgoals — use /goal add <criterion> to add criteria)".into()
            }
            Some(s) => s.render_subgoals_block(),
        }
    }

    /// `add_gate`.
    pub fn add_gate(&mut self, command: &str, freeze: &[String]) -> Result<GoalGate, String> {
        let cwd = self.env.cwd.clone();
        let s = self.require_goal()?;
        let command = command.trim();
        if command.is_empty() {
            return Err("gate command is empty".into());
        }
        let mut frozen = Vec::new();
        for p in freeze {
            let d = freeze_digest(p, cwd.as_deref(), true)
                .map_err(|e| format!("cannot freeze {p}: {e}"))?;
            frozen.push((p.clone(), d));
        }
        let gate = GoalGate {
            command: command.into(),
            timeout_seconds: DEFAULT_GATE_TIMEOUT_SECONDS,
            max_retries: DEFAULT_GATE_MAX_RETRIES,
            attempts: 0,
            last_exit_code: None,
            last_output_tail: String::new(),
            frozen,
        };
        s.gates.push(gate.clone());
        self.save();
        Ok(gate)
    }

    pub fn remove_gate(&mut self, idx: i64) -> Result<String, String> {
        let s = self.require_goal()?;
        let i = Self::pop_index(s.gates.len(), idx)?;
        let g = s.gates.remove(i);
        self.save();
        Ok(g.command)
    }

    pub fn clear_gates(&mut self) -> Result<usize, String> {
        let s = self.require_goal()?;
        let n = std::mem::take(&mut s.gates).len();
        self.save();
        Ok(n)
    }

    /// `render_gates`.
    pub fn render_gates(&self) -> String {
        let Some(s) = &self.state else {
            return "(no active goal)".into();
        };
        if s.gates.is_empty() {
            return "(no quality gates — use /goal gate add <command> to require one)".into();
        }
        s.gates
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let status = match g.last_exit_code {
                    Some(0) => " ✓ passing".to_string(),
                    Some(c) => format!(
                        " ✗ failing (exit {c}, attempt {}/{})",
                        g.attempts, g.max_retries
                    ),
                    None => String::new(),
                };
                let lock = if g.frozen.is_empty() {
                    String::new()
                } else {
                    format!(
                        " (frozen: {})",
                        g.frozen
                            .iter()
                            .map(|(p, _)| p.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                format!("- {}. $ {}{lock}{status}", i + 1, g.command)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn render_contract(&self) -> String {
        match &self.state {
            None => "(no active goal)".into(),
            Some(s) if s.has_contract() => s.contract.render_block(),
            Some(_) => "(no completion contract — set one with /goal draft <objective> or inline field: value lines)".into(),
        }
    }

    /// `_check_gates`: a decision when a gate failed, else None.
    async fn check_gates(&mut self) -> Option<Decision> {
        let gates = self.state.as_ref()?.gates.clone();
        if gates.is_empty() {
            return None;
        }
        let cwd = self.env.cwd.clone().filter(|c| c.is_dir());
        if let Some(c) = self.env.cwd.as_ref().filter(|c| !c.is_dir()) {
            let refusal = format!(
                "the session workspace {} is not a directory on this host, and running gates anywhere else would check a different project",
                c.display()
            );
            return Some(self.pause_decision(
                format!("quality gates not run: {refusal}"),
                "gate_failed",
                &format!("gates not run: {refusal}"),
                format!("⏸ Goal paused — quality gates not run: {refusal}. Fix the workspace or /goal gate remove the gates, then /goal resume."),
            ));
        }
        for (i, gate) in gates.iter().enumerate() {
            let mut changed = gate.changed_frozen_paths(cwd.as_deref());
            let (passed, exit_code, tail) = if !changed.is_empty() {
                (
                    false,
                    -1,
                    format!(
                        "[gate not run: frozen path(s) changed since the gate was added: {}. Restore them exactly (for example `git checkout -- <path>`); this gate cannot pass while a file it freezes differs. Fix the code under test, not the check.]",
                        changed.join(", ")
                    ),
                )
            } else {
                let (passed, code, tail) = run_gate(gate, cwd.as_deref()).await;
                changed = if passed {
                    gate.changed_frozen_paths(cwd.as_deref())
                } else {
                    Vec::new()
                };
                if !changed.is_empty() {
                    (
                        false,
                        -1,
                        format!(
                            "[gate result discarded: frozen path(s) changed while it ran: {}. Restore them exactly and stop anything that rewrites them.]",
                            changed.join(", ")
                        ),
                    )
                } else {
                    (passed, code, tail)
                }
            };
            let s = self.state.as_mut()?;
            let g = &mut s.gates[i];
            g.last_exit_code = Some(exit_code);
            g.last_output_tail = tail.clone();
            if passed {
                g.attempts = 0;
                continue;
            }
            g.attempts += 1;
            let (attempts, max_retries, command) = (g.attempts, g.max_retries, g.command.clone());
            let failure = if changed.is_empty() {
                format!("exit {exit_code}")
            } else {
                format!("frozen path(s) changed: {}", changed.join(", "))
            };
            if attempts > max_retries {
                return Some(self.pause_decision(
                    format!("quality gate exhausted {} retries: $ {command}", attempts - 1),
                    "gate_failed",
                    &format!("gate exhausted retries: $ {command}"),
                    format!("⏸ Goal paused — quality gate still failing after {max_retries} retries: $ {command} ({failure}). Fix it manually or /goal gate remove it, then /goal resume."),
                ));
            }
            let (goal, turns, max_turns) = (s.goal.clone(), s.turns_used, s.max_turns);
            self.save();
            let tail = if tail.is_empty() {
                "(no output)".to_string()
            } else {
                tail
            };
            let prompt = fill(
                CONTINUATION_PROMPT_GATE_FAILED_TEMPLATE,
                &[
                    ("goal", &goal),
                    ("command", &command),
                    ("exit_code", &exit_code.to_string()),
                    ("attempt", &attempts.to_string()),
                    ("max_retries", &max_retries.to_string()),
                    ("output", &tail),
                ],
            );
            return Some(decision(
                Some("active"),
                true,
                Some(prompt),
                "gate_failed",
                &format!("gate failed ({failure}): $ {command}"),
                format!(
                    "✗ Quality gate failed ({failure}; {turns}/{max_turns} turns, attempt {attempts}/{max_retries}): $ {command}"
                ),
            ));
        }
        self.save();
        None
    }

    fn park(&mut self, reason: &str, f: impl FnOnce(&mut GoalState)) -> Result<(), String> {
        let s = self.require_active()?;
        s.clear_wait();
        f(s);
        let r = reason.trim();
        s.waiting_reason = (!r.is_empty()).then(|| r.to_string());
        s.waiting_since = now();
        self.save();
        Ok(())
    }

    /// `wait_on` (`/goal wait <pid>`).
    pub fn wait_on(&mut self, pid: i64, reason: &str) -> Result<(), String> {
        self.require_active()?;
        if pid <= 0 {
            return Err("pid must be a positive integer".into());
        }
        if !hermes_core::pid_alive(pid) {
            return Err("pid is not alive on this host".into());
        }
        self.park(reason, |s| s.waiting_on_pid = Some(pid))
    }

    pub fn wait_on_session(&mut self, sid: &str, reason: &str) -> Result<(), String> {
        self.require_active()?;
        let sid = sid.trim().to_string();
        if sid.is_empty() {
            return Err("session_id must be a non-empty string".into());
        }
        self.park(reason, |s| s.waiting_on_session = Some(sid))
    }

    pub fn wait_for_seconds(
        &mut self,
        seconds: i64,
        reason: &str,
        on_delegations: i64,
    ) -> Result<(), String> {
        self.require_active()?;
        if seconds <= 0 {
            return Err("seconds must be a positive integer".into());
        }
        self.park(reason, |s| {
            s.waiting_until = now() + seconds as f64;
            s.waiting_on_delegations = on_delegations.max(0);
        })
    }

    /// `stop_waiting`.
    pub fn stop_waiting(&mut self) -> bool {
        let Some(s) = self.state.as_mut() else {
            return false;
        };
        if s.waiting_on_pid.is_none() && s.waiting_on_session.is_none() && s.waiting_until == 0.0 {
            return false;
        }
        s.clear_wait();
        self.save();
        true
    }

    /// `is_waiting`: a barrier is set and not yet satisfied (lazily cleared once satisfied).
    pub fn is_waiting(&mut self, active_delegations: i64) -> bool {
        let Some(s) = self.state.as_ref() else {
            return false;
        };
        let mut still = if let Some(ws) = &s.waiting_on_session {
            self.env.session_waiting(ws)
        } else if let Some(pid) = s.waiting_on_pid {
            hermes_core::pid_alive(pid)
        } else if s.waiting_until != 0.0 {
            let mut st = now() < s.waiting_until;
            if st && s.waiting_on_delegations > 0 && active_delegations < s.waiting_on_delegations {
                st = false;
            }
            st
        } else {
            return false;
        };
        if still
            && s.waiting_since != 0.0
            && s.waiting_until == 0.0
            && now() - s.waiting_since > MAX_BARRIER_WAIT_S
        {
            still = false;
        }
        if !still {
            self.stop_waiting();
        }
        still
    }

    fn budget_pause(&mut self, verdict: &str, reason: &str, note: &str) -> Decision {
        let (u, m) = self
            .state
            .as_ref()
            .map_or((0, 0), |s| (s.turns_used, s.max_turns));
        self.pause_decision(
            format!("turn budget exhausted ({u}/{m})"),
            verdict,
            reason,
            format!("⏸ Goal paused — {u}/{m} turns used{note}. Use /goal resume to keep going, or /goal clear to stop."),
        )
    }

    /// `evaluate_after_turn`: gates, then the judge; updates state and returns the decision.
    pub async fn evaluate_after_turn(
        &mut self,
        last_response: &str,
        background: &[Value],
        active_delegations: i64,
    ) -> Decision {
        let Some(status) = self.state.as_ref().map(|s| s.status.clone()) else {
            return decision(
                None,
                false,
                None,
                "inactive",
                "no active goal",
                String::new(),
            );
        };
        if status != "active" {
            return decision(
                Some(&status),
                false,
                None,
                "inactive",
                "no active goal",
                String::new(),
            );
        }
        if self.is_waiting(active_delegations) {
            let s = self.state.as_ref().expect("goal");
            let tgt = if let Some(ws) = &s.waiting_on_session {
                format!("session {ws}")
            } else if let Some(pid) = s.waiting_on_pid {
                format!("pid {pid}")
            } else {
                format!("{}s remaining", ((s.waiting_until - now()) as i64).max(0))
            };
            let reason = s.waiting_reason.clone().unwrap_or(tgt.clone());
            return decision(
                Some("active"),
                false,
                None,
                "waiting",
                &reason,
                format!("⏳ Goal parked — waiting on {tgt}: {reason}"),
            );
        }
        {
            let s = self.state.as_mut().expect("goal");
            s.turns_used += 1;
            s.last_turn_at = now();
        }
        if let Some(d) = self.check_gates().await {
            let s = self.state.as_ref().expect("goal");
            if d.should_continue && s.turns_used >= s.max_turns {
                return self.budget_pause(
                    "gate_failed",
                    &d.reason,
                    " (a quality gate is still failing)",
                );
            }
            return d;
        }
        let (goal, subgoals, contract) = {
            let s = self.state.as_ref().expect("goal");
            (
                s.goal.clone(),
                s.subgoals.clone(),
                s.has_contract().then(|| s.contract.clone()),
            )
        };
        let j = judge_goal(
            &self.env.judge,
            &goal,
            last_response,
            &subgoals,
            background,
            contract.as_ref(),
            active_delegations,
        )
        .await;
        {
            let s = self.state.as_mut().expect("goal");
            s.last_verdict = Some(j.verdict.clone());
            s.last_reason = Some(j.reason.clone());
            s.consecutive_parse_failures = if j.parse_failed {
                s.consecutive_parse_failures + 1
            } else {
                0
            };
            s.consecutive_transport_failures = if j.transport_failed {
                s.consecutive_transport_failures + 1
            } else {
                0
            };
        }
        let reason = j.reason.clone();
        if j.verdict == "wait"
            && let Some(w) = &j.wait
        {
            let parked = match w {
                WaitDirective::Session(sid) => self
                    .wait_on_session(sid, &reason)
                    .ok()
                    .map(|()| format!("session {sid}")),
                WaitDirective::Pid(pid) => self
                    .wait_on(*pid, &reason)
                    .ok()
                    .map(|()| format!("pid {pid}")),
                WaitDirective::Seconds(n) => self
                    .wait_for_seconds(*n, &reason, active_delegations)
                    .ok()
                    .map(|()| format!("{n}s")),
            };
            if let Some(tgt) = parked {
                return decision(
                    Some("active"),
                    false,
                    None,
                    "wait",
                    &reason,
                    format!("⏳ Goal parked (judge) — waiting on {tgt}: {reason}"),
                );
            }
        }
        if j.verdict == "blocked" {
            return self.pause_decision(
                format!("judged unachievable: {reason}"),
                "blocked",
                &reason,
                format!("🚫 Goal judged unachievable — paused: {reason} Re-scope with /goal set, or override with /goal resume."),
            );
        }
        if j.verdict == "done" {
            if let Some(s) = self.state.as_mut() {
                s.status = "done".into();
            }
            self.save();
            return decision(
                Some("done"),
                false,
                None,
                "done",
                &reason,
                format!("✓ Goal achieved: {reason}"),
            );
        }
        let (n_tx, n_parse, used, max) = {
            let s = self.state.as_ref().expect("goal");
            (
                s.consecutive_transport_failures,
                s.consecutive_parse_failures,
                s.turns_used,
                s.max_turns,
            )
        };
        if n_tx >= DEFAULT_MAX_CONSECUTIVE_TRANSPORT_FAILURES {
            return self.pause_decision(
                format!("judge API unreachable {n_tx} turns in a row (check auxiliary.goal_judge provider/key in config.yaml)"),
                "continue",
                &reason,
                format!("⏸ Goal paused — judge API returned errors ({n_tx} turns). Check the goal_judge provider/key in {}", fill(JUDGE_CONFIG_HINT, &[("provider", "deepseek"), ("model", "deepseek-flash")])),
            );
        }
        if n_parse >= DEFAULT_MAX_CONSECUTIVE_PARSE_FAILURES {
            return self.pause_decision(
                format!("judge model returned unparseable output {n_parse} turns in a row"),
                "continue",
                &reason,
                format!("⏸ Goal paused — the judge model ({n_parse} turns) isn't returning the required JSON verdict. Route the judge to a stricter model in {}", fill(JUDGE_CONFIG_HINT, &[("provider", "openrouter"), ("model", "google/gemini-3-flash-preview")])),
            );
        }
        if used >= max {
            return self.budget_pause("continue", &reason, "");
        }
        self.save();
        decision(
            Some("active"),
            true,
            self.next_continuation_prompt(),
            "continue",
            &reason,
            format!("↻ Continuing toward goal ({used}/{max}): {reason}"),
        )
    }

    /// `next_continuation_prompt`.
    pub fn next_continuation_prompt(&self) -> Option<String> {
        let s = self.state.as_ref().filter(|s| s.status == "active")?;
        Some(if s.has_contract() {
            let mut block = s.contract.render_block();
            if !s.subgoals.is_empty() {
                block = format!("{block}\n{}", render_extra_criteria(&s.subgoals));
            }
            fill(
                CONTINUATION_PROMPT_WITH_CONTRACT_TEMPLATE,
                &[("goal", &s.goal), ("contract_block", &block)],
            )
        } else if !s.subgoals.is_empty() {
            fill(
                CONTINUATION_PROMPT_WITH_SUBGOALS_TEMPLATE,
                &[
                    ("goal", &s.goal),
                    ("subgoals_block", &s.render_subgoals_block()),
                ],
            )
        } else {
            fill(CONTINUATION_PROMPT_TEMPLATE, &[("goal", &s.goal)])
        })
    }
}

// ── /goal command (`goal_command.py`) ─────────────────────────────────────────────────────

/// `GoalCommandResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GoalCommandResult {
    pub output: String,
    pub prompt: Option<String>,
    pub kickoff: bool,
    pub clear_pending: Option<String>,
    pub error: bool,
}

fn out(s: impl Into<String>) -> GoalCommandResult {
    GoalCommandResult {
        output: s.into(),
        ..Default::default()
    }
}

fn err(s: impl Into<String>) -> GoalCommandResult {
    GoalCommandResult {
        output: s.into(),
        error: true,
        ..Default::default()
    }
}

const EXACT: &[&str] = &[
    "", "status", "show", "pause", "resume", "continue", "unpause", "clear", "stop", "done",
    "unwait", "subgoals",
];
const BARE_CONTROL: &[&str] = &[
    "resume", "continue", "unpause", "pause", "status", "show", "unwait", "subgoals",
];

/// `is_goal_control`.
pub fn is_goal_control(arg: &str) -> bool {
    let n = arg.trim().to_lowercase();
    let first = n.split_whitespace().next().unwrap_or("");
    EXACT.contains(&n.as_str())
        || BARE_CONTROL.contains(&first)
        || ["wait", "gate", "add", "remove"].contains(&first)
}

fn exact(mgr: &mut GoalManager, verb: &str) -> GoalCommandResult {
    match verb {
        "" | "status" => out(mgr.status_line()),
        "show" => out(format!("{}\n{}", mgr.status_line(), mgr.render_contract())),
        "pause" => match mgr.pause("user-paused").map(|s| s.goal.clone()) {
            Some(g) => GoalCommandResult {
                output: format!("⏸ Goal paused: {g}"),
                clear_pending: Some("pause".into()),
                ..Default::default()
            },
            None => out("No goal set."),
        },
        "resume" | "continue" | "unpause" => match mgr.resume(true).map(|s| s.goal.clone()) {
            None => out("No goal to resume."),
            Some(g) => GoalCommandResult {
                output: format!("▶ Goal resumed: {g}"),
                prompt: mgr.next_continuation_prompt(),
                ..Default::default()
            },
        },
        "clear" | "stop" | "done" => {
            let had = mgr.has_goal();
            mgr.clear();
            GoalCommandResult {
                output: if had {
                    "✓ Goal cleared."
                } else {
                    "No active goal."
                }
                .into(),
                clear_pending: Some("clear".into()),
                ..Default::default()
            }
        }
        "unwait" => out(if mgr.stop_waiting() {
            "▶ Wait barrier cleared — goal loop resumes."
        } else {
            "No wait barrier set."
        }),
        _ => subgoals(mgr),
    }
}

fn subgoals(mgr: &GoalManager) -> GoalCommandResult {
    if !mgr.has_goal() {
        return out("No active goal. Set one with /goal <text>.");
    }
    out(format!("{}\n{}", mgr.status_line(), mgr.render_subgoals()))
}

static FREEZE_FLAG: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"^--freeze(?:=|\s+)(?:"([^"]*)"|'([^']*)'|(\S+))\s*"#).unwrap()
});

fn gate(mgr: &mut GoalManager, arg: &str) -> GoalCommandResult {
    if arg.is_empty() || arg.eq_ignore_ascii_case("list") {
        return out(mgr.render_gates());
    }
    let (verb, rest) = match arg.split_once(char::is_whitespace) {
        Some((v, r)) => (v.to_lowercase(), r.trim().to_string()),
        None => (arg.to_lowercase(), String::new()),
    };
    let known = ["add", "remove", "rm", "clear"].contains(&verb.as_str());
    if !known || (verb == "clear" && !rest.is_empty()) || (verb != "clear" && rest.is_empty()) {
        return err(
            "Usage: /goal gate [list | add [--freeze <path>] <command> | remove <N> | clear]",
        );
    }
    let op = if verb == "rm" {
        "remove"
    } else {
        verb.as_str()
    };
    let r: Result<String, String> = match verb.as_str() {
        "add" => (|| {
            let mut rest = rest.as_str();
            let mut freeze = Vec::new();
            while let Some(c) = FREEZE_FLAG.captures(rest) {
                let values: Vec<String> = match c.get(1).or(c.get(2)) {
                    Some(q) => vec![q.as_str().to_string()],
                    None => c[3].split(',').map(str::to_owned).collect(),
                };
                if values.iter().any(String::is_empty) {
                    return Err("--freeze needs a path".to_string());
                }
                freeze.extend(values);
                rest = &rest[c.get(0).map_or(0, |m| m.end())..];
            }
            let g = mgr.add_gate(rest, &freeze)?;
            let frozen = if freeze.is_empty() {
                String::new()
            } else {
                format!(
                    " Frozen: {} (any edit to them fails the gate).",
                    g.frozen
                        .iter()
                        .map(|(p, _)| p.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            Ok(format!(
                "⚿ Gate added: $ {} ({} retries, {}s timeout). It must pass before the goal can complete.{frozen}",
                g.command, g.max_retries, g.timeout_seconds
            ))
        })(),
        "remove" | "rm" => rest
            .parse::<i64>()
            .map_err(|_| {
                format!(
                    "invalid literal for int() with base 10: {}",
                    hermes_core::pyjson::py_repr_str(&rest)
                )
            })
            .and_then(|n| mgr.remove_gate(n))
            .map(|c| format!("✓ Gate removed: $ {c}")),
        _ => mgr
            .clear_gates()
            .map(|n| format!("✓ Cleared {}.", plural(n, "gate"))),
    };
    match r {
        Ok(o) => out(o),
        Err(e) => err(format!("/goal gate {op}: {e}")),
    }
}

/// `dispatch_goal_command`. `authorize_gate` returns a denial (or None) for `/goal gate add`.
pub async fn dispatch_goal_command(
    mgr: &mut GoalManager,
    arg: &str,
    authorize_gate: &(dyn Fn() -> Option<String> + Send + Sync),
    last_user_message: &Value,
) -> GoalCommandResult {
    let arg = arg.trim();
    let (verb, rest) = match arg.split_once(char::is_whitespace) {
        Some((v, r)) => (v.to_lowercase(), r.trim().to_string()),
        None => (arg.to_lowercase(), String::new()),
    };
    if verb == "--" {
        return set(mgr, &rest, false, last_user_message).await;
    }
    let lower = arg.to_lowercase();
    if EXACT.contains(&lower.as_str()) {
        return exact(mgr, &lower);
    }
    if BARE_CONTROL.contains(&verb.as_str()) {
        let mut r = exact(mgr, &verb);
        r.output += &format!(
            "\n(ignored {}: a control command never sets goal text — use /goal -- <text> when the goal really starts with a control word.)",
            hermes_core::pyjson::py_repr_str(&rest)
        );
        return r;
    }
    match verb.as_str() {
        "wait" => {
            if rest.is_empty() {
                return err("Usage: /goal wait <pid> [reason]");
            }
            let (pid, reason) = match rest.split_once(char::is_whitespace) {
                Some((p, r)) => (p, r.trim()),
                None => (rest.as_str(), ""),
            };
            let Ok(pid) = pid.parse::<i64>() else {
                return err("/goal wait: <pid> must be an integer process id.");
            };
            match mgr.wait_on(pid, reason) {
                Ok(()) => {
                    let suffix = if reason.is_empty() {
                        String::new()
                    } else {
                        format!(" ({reason})")
                    };
                    out(format!(
                        "⏳ Goal parked on pid {pid}{suffix}. Loop pauses until it exits."
                    ))
                }
                Err(e) => err(format!("/goal wait: {e}")),
            }
        }
        "gate" => {
            if rest
                .split_whitespace()
                .next()
                .is_some_and(|v| v.eq_ignore_ascii_case("add"))
                && let Some(denial) = authorize_gate()
            {
                return err(denial);
            }
            gate(mgr, &rest)
        }
        "add" | "remove" => {
            if !mgr.has_goal() {
                return subgoals(mgr);
            }
            if verb == "add" {
                if rest.is_empty() {
                    return err(
                        "Usage: /goal add <criterion> (use /goal -- <text> for a goal that starts with 'add')",
                    );
                }
                return match mgr.add_subgoal(&rest) {
                    Ok(t) => out(format!(
                        "✓ Added subgoal {}: {t}",
                        mgr.state().map_or(0, |s| s.subgoals.len())
                    )),
                    Err(e) => err(format!("/goal add: {e}")),
                };
            }
            if rest.eq_ignore_ascii_case("all") {
                return match mgr.clear_subgoals() {
                    Ok(0) => out("No subgoals to clear."),
                    Ok(n) => out(format!("✓ Cleared {}.", plural(n, "subgoal"))),
                    Err(e) => err(format!("/goal remove: {e}")),
                };
            }
            let Ok(index) = rest.parse::<i64>() else {
                return err(
                    "Usage: /goal remove <N|all> (N is the 1-based subgoal number from /goal subgoals; use /goal -- <text> for a goal that starts with 'remove')",
                );
            };
            match mgr.remove_subgoal(index) {
                Ok(t) => out(format!("✓ Removed subgoal {index}: {t}")),
                Err(e) => err(format!("/goal remove: {e}")),
            }
        }
        "draft" => set(mgr, &rest, true, last_user_message).await,
        _ => set(mgr, arg, false, last_user_message).await,
    }
}

async fn set(
    mgr: &mut GoalManager,
    arg: &str,
    drafting: bool,
    last_user_message: &Value,
) -> GoalCommandResult {
    let (headline, contract) = if drafting {
        if arg.is_empty() {
            return err("Usage: /goal draft <objective in plain language>");
        }
        let judge = mgr.env.judge.clone();
        (arg.to_string(), draft_contract(&judge, arg).await)
    } else {
        let (h, c) = parse_contract(arg);
        (h, (!c.is_empty()).then_some(c))
    };
    let previous = mgr
        .state()
        .filter(|_| mgr.has_goal())
        .map(|s| s.goal.clone())
        .unwrap_or_default();
    let text = if headline.is_empty() { arg } else { &headline };
    let state = match mgr.set(text, None, contract) {
        Ok(s) => s.clone(),
        Err(e) => return err(format!("Invalid goal: {e}")),
    };
    let mut output = format!(
        "⊙ Goal set ({}-turn budget): {}",
        state.max_turns, state.goal
    );
    if !previous.is_empty() && previous != state.goal {
        output += &format!("\n(replaced the previous goal)\n  was: {previous}");
    }
    if state.has_contract() {
        let label = if drafting {
            "Drafted completion contract:"
        } else {
            "Completion contract:"
        };
        output += &format!("\n{label}\n{}", state.contract.render_block());
    }
    if drafting {
        output += if state.has_contract() {
            "\nTighten any field by re-setting the goal with inline lines (e.g. verify: <command>), then /goal resume. Use /goal show to review."
        } else {
            "\nCouldn't draft a contract (aux model unavailable) — running as a free-form goal. The per-turn judge still applies."
        };
    } else {
        let against = if state.has_contract() {
            " against the contract above"
        } else {
            ""
        };
        output += &format!(
            "\nAfter each turn, a judge model checks if the goal is done{against}. Hermes keeps working until it is, you pause/clear it, or the budget is exhausted. Use /goal status, /goal show, /goal pause, /goal resume, /goal clear."
        );
    }
    GoalCommandResult {
        output,
        prompt: Some(goal_kick_prompt(&state.goal, last_user_message)),
        kickoff: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Arc<Store>) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path().join("state.db"), Default::default()).unwrap();
        (d, Arc::new(s))
    }

    fn env(reply: Result<&'static str, &'static str>) -> GoalEnv {
        GoalEnv {
            judge: Arc::new(move |_, _| {
                Box::pin(async move { reply.map(str::to_owned).map_err(str::to_owned) })
            }),
            processes: None,
            cwd: None,
        }
    }

    #[test]
    fn contract_parsing_and_rendering() {
        let (h, c) = parse_contract("ship the API\nverify: cargo test\nscope: src/\nnot a field");
        assert_eq!(h, "ship the API not a field");
        assert_eq!(
            c.render_block(),
            "- Verification: cargo test\n- Boundaries: src/"
        );
        assert!(parse_contract("plain goal").1.is_empty());
    }

    #[test]
    fn judge_reply_parsing_is_fail_open() {
        assert_eq!(parse_judge_response("").0, "continue");
        assert!(parse_judge_response("").2);
        let (v, r, pf, _) = parse_judge_response("nope");
        assert_eq!((v.as_str(), pf), ("continue", true));
        assert_eq!(r, "judge reply was not JSON: 'nope'");
        assert_eq!(
            parse_judge_response("```json\n{\"verdict\":\"DONE\",\"reason\":\"ok\"}\n```").0,
            "done"
        );
        assert_eq!(
            parse_judge_response("{\"done\": true}").1,
            "no reason provided"
        );
        assert_eq!(
            parse_judge_response("{\"verdict\":\"wait\",\"wait_on_pid\":42,\"reason\":\"ci\"}").3,
            Some(WaitDirective::Pid(42))
        );
        let (v, r, _, w) = parse_judge_response("{\"verdict\":\"wait\",\"reason\":\"x\"}");
        assert_eq!((v.as_str(), w), ("continue", None));
        assert_eq!(r, "x (wait verdict had no target — continuing)");
    }

    #[test]
    fn state_round_trips_through_state_meta() {
        let (_d, s) = store();
        let mut m = GoalManager::new(s.clone(), "sid", 5, env(Ok("")));
        m.set("do it", None, None).unwrap();
        m.add_subgoal("tests pass").unwrap();
        let again = GoalManager::new(s.clone(), "sid", 5, env(Ok("")));
        assert_eq!(again.state().unwrap().subgoals, ["tests pass"]);
        assert_eq!(
            again.status_line(),
            "⊙ Goal (active, 0/5 turns, 1 subgoal): do it"
        );
        let raw = s.get_meta("goal:sid").unwrap().unwrap();
        assert!(raw.starts_with(
            "{\"goal\": \"do it\", \"status\": \"active\", \"turns_used\": 0, \"max_turns\": 5,"
        ));
        assert!(migrate_goal_to_session(&s, "sid", "sid2"));
        assert_eq!(load_goal(&s, "sid").unwrap().status, "cleared");
        assert_eq!(load_goal(&s, "sid2").unwrap().goal, "do it");
    }

    #[tokio::test]
    async fn evaluate_after_turn_verdicts() {
        let (_d, s) = store();
        let mut m = GoalManager::new(
            s.clone(),
            "a",
            3,
            env(Ok("{\"verdict\":\"continue\",\"reason\":\"more\"}")),
        );
        m.set("g", None, None).unwrap();
        let d = m.evaluate_after_turn("did a step", &[], 0).await;
        assert!(d.should_continue);
        assert_eq!(d.message, "↻ Continuing toward goal (1/3): more");
        assert_eq!(
            d.continuation_prompt.unwrap(),
            "[Continuing toward your standing goal]\nGoal: g\n\nContinue working toward this goal. Take the next concrete step. If you believe the goal is complete, state so explicitly and stop. If you are blocked and need input from the user, say so clearly and stop."
        );
        m.evaluate_after_turn("x", &[], 0).await;
        let d = m.evaluate_after_turn("x", &[], 0).await;
        assert_eq!(d.status.as_deref(), Some("paused"));
        assert_eq!(
            d.message,
            "⏸ Goal paused — 3/3 turns used. Use /goal resume to keep going, or /goal clear to stop."
        );

        let mut done = GoalManager::new(
            s.clone(),
            "b",
            3,
            env(Ok("{\"verdict\":\"done\",\"reason\":\"shipped\"}")),
        );
        done.set("g", None, None).unwrap();
        assert_eq!(
            done.evaluate_after_turn("x", &[], 0).await.message,
            "✓ Goal achieved: shipped"
        );
        assert_eq!(load_goal(&s, "b").unwrap().status, "done");

        let mut blocked = GoalManager::new(
            s.clone(),
            "c",
            3,
            env(Ok("{\"verdict\":\"blocked\",\"reason\":\"needs a key.\"}")),
        );
        blocked.set("g", None, None).unwrap();
        assert_eq!(
            blocked.evaluate_after_turn("x", &[], 0).await.message,
            "🚫 Goal judged unachievable — paused: needs a key. Re-scope with /goal set, or override with /goal resume."
        );

        // Transport failures fail open until five in a row pause the goal.
        let mut broken = GoalManager::new(s.clone(), "d", 50, env(Err("ConnectError: refused")));
        broken.set("g", None, None).unwrap();
        for _ in 0..4 {
            assert!(
                broken
                    .evaluate_after_turn("x", &[], 0)
                    .await
                    .should_continue
            );
        }
        let d = broken.evaluate_after_turn("x", &[], 0).await;
        assert!(
            d.message
                .starts_with("⏸ Goal paused — judge API returned errors (5 turns).")
        );
    }

    #[tokio::test]
    async fn failing_gate_short_circuits_the_judge() {
        let (_d, s) = store();
        let mut m = GoalManager::new(s, "a", 5, env(Ok("{\"verdict\":\"done\"}")));
        m.set("g", None, None).unwrap();
        // Gates run through the platform shell (`sh -c` / `cmd /c`, like `shell=True`).
        let cmd = if cfg!(windows) {
            "echo boom& exit 3"
        } else {
            "echo boom; exit 3"
        };
        m.add_gate(cmd, &[]).unwrap();
        let d = m.evaluate_after_turn("all done", &[], 0).await;
        assert_eq!(d.verdict, "gate_failed");
        assert!(d.should_continue);
        assert_eq!(
            d.message,
            format!("✗ Quality gate failed (exit 3; 1/5 turns, attempt 1/3): $ {cmd}")
        );
        assert!(
            d.continuation_prompt
                .unwrap()
                .contains("Exit code: 3\nOutput (tail):\n```\nboom\n")
        );
        assert_eq!(
            m.render_gates(),
            format!("- 1. $ {cmd} ✗ failing (exit 3, attempt 1/3)")
        );
    }

    #[tokio::test]
    async fn goal_command_surface() {
        let (_d, s) = store();
        let mut m = GoalManager::new(s, "a", 20, env(Ok("")));
        let none = || None;
        let empty = Value::String(String::new());
        let r = dispatch_goal_command(&mut m, "", &none, &empty).await;
        assert_eq!(r.output, "No active goal. Set one with /goal <text>.");
        let r = dispatch_goal_command(&mut m, "write the docs", &none, &empty).await;
        assert!(r.kickoff);
        assert_eq!(r.prompt.as_deref(), Some("write the docs"));
        assert!(r.output.starts_with(
            "⊙ Goal set (20-turn budget): write the docs\nAfter each turn, a judge model"
        ));
        let r = dispatch_goal_command(&mut m, "pause now", &none, &empty).await;
        assert_eq!(
            r.output,
            "⏸ Goal paused: write the docs\n(ignored 'now': a control command never sets goal text — use /goal -- <text> when the goal really starts with a control word.)"
        );
        let r = dispatch_goal_command(&mut m, "resume", &none, &empty).await;
        assert!(
            r.prompt
                .unwrap()
                .starts_with("[Continuing toward your standing goal]")
        );
        let r = dispatch_goal_command(&mut m, "add docs build", &none, &empty).await;
        assert_eq!(r.output, "✓ Added subgoal 1: docs build");
        let r = dispatch_goal_command(&mut m, "remove 7", &none, &empty).await;
        assert_eq!(
            (r.output.as_str(), r.error),
            ("/goal remove: index out of range (1..1)", true)
        );
        let r = dispatch_goal_command(&mut m, "gate add pytest", &|| Some("denied".into()), &empty)
            .await;
        assert_eq!((r.output.as_str(), r.error), ("denied", true));
        let r = dispatch_goal_command(&mut m, "wait abc", &none, &empty).await;
        assert_eq!(r.output, "/goal wait: <pid> must be an integer process id.");
        let r = dispatch_goal_command(&mut m, "clear", &none, &empty).await;
        assert_eq!(r.output, "✓ Goal cleared.");
    }

    #[test]
    fn kick_prompt_points_at_a_repasted_goal() {
        let long = "x ".repeat(300);
        assert_eq!(
            goal_kick_prompt(&long, &Value::String(long.clone())),
            GOAL_ALREADY_SEEN_KICK
        );
        assert_eq!(
            goal_kick_prompt("short", &Value::String("short".into())),
            "short"
        );
    }
}
