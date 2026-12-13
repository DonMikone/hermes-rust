//! Tool-result pruning before compaction (`_prune_old_tool_results` and the passes it runs), one-line
//! tool-result summaries (`_summarize_tool_result`), image retirement, skill prune markers and the lean
//! stale-tail demotion (`context_compressor.py`, `context_compressor_prune.py`, `context_compressor_tail.py`).

use super::text::*;
use hermes_core::pyjson::py_str;
use hermes_llm::Message;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

pub const PRUNE_MIN_CHARS: usize = 200;
const SKILL_PRUNE_RECENT_WINDOW: usize = 10;
const MAX_KEEP_TOOL_IMAGES: usize = 3;
const LEAN_TAIL_KEEP_TOOL_ROUNDS: usize = 6;
const LEAN_TAIL_DEMOTE_MIN_CHARS: usize = 1_500;
const UNREAD_STUB_EXCERPT_CHARS: usize = 600;
pub const PRESSURE_KEEP_RECENT_MESSAGES: usize = 3;

/// `tool_call_id -> (name, raw arguments)` over every assistant tool call (`_tool_calls_by_id`).
pub type CallMap = HashMap<String, (String, String)>;

pub fn calls_by_id(msgs: &[Message]) -> CallMap {
    let mut out = CallMap::new();
    for m in msgs.iter().filter(|m| m.role == "assistant") {
        for tc in tool_calls(m) {
            out.insert(call_id(tc), call_name_args(tc));
        }
    }
    out
}

// ── skill markers ─────────────────────────────────────────────────────────────────────────

/// `_skill_pruned_marker`.
pub fn skill_pruned_marker(skill: &str) -> String {
    format!(
        "{SKILL_PRUNED_MARKER_PREFIX} content lost in compression; reload with skill_view(name='{skill}')]"
    )
}

static SKILL_PRUNED_MARKER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\[SKILL_PRUNED:[^\]]*?reload with skill_view\(name='([^']+)'\)")
        .expect("regex")
});
static SKILL_NAME_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"^\[IMPORTANT: The user has invoked the "([^"]*)""#).expect("regex")
});
static AUTO_LOAD_HEADER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"\[IMPORTANT: The "([^"]*)" skill is auto-loaded\. Follow its instructions for this session\.\]"#)
        .expect("regex")
});
const SKILL_INVOCATION_PREFIX: &str = "[IMPORTANT: The user has invoked the ";
const SINGLE_SKILL_MARKER: &str = "The full skill content is loaded below.]";
const SINGLE_SKILL_INSTRUCTION: &str =
    "The user has provided the following instruction alongside the skill invocation: ";

/// `_extract_pruned_skill_names`.
pub fn extract_pruned_skill_names(text: &str) -> Vec<String> {
    dedup(
        SKILL_PRUNED_MARKER_RE
            .captures_iter(text)
            .map(|c| c[1].to_string()),
    )
}

fn dedup(items: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.filter(|s| seen.insert(s.clone())).collect()
}

/// `skills_loaded_by_scaffold`.
// ponytail: single `/skill` invocations and auto-load headers; bundle/stacked headers are not parsed.
pub fn skills_loaded_by_scaffold(content: &str) -> Vec<String> {
    if content.starts_with("[IMPORTANT: The \"")
        && AUTO_LOAD_HEADER_RE
            .find(content)
            .is_some_and(|m| m.start() == 0)
    {
        return AUTO_LOAD_HEADER_RE
            .captures_iter(content)
            .map(|c| c[1].to_string())
            .collect();
    }
    if !content.starts_with(SKILL_INVOCATION_PREFIX) {
        return vec![];
    }
    let header = content.split('\n').next().unwrap_or_default();
    match SKILL_NAME_RE.captures(content) {
        Some(c) if header.ends_with(SINGLE_SKILL_MARKER) && !c[1].is_empty() => {
            vec![c[1].to_string()]
        }
        _ => vec![],
    }
}

/// `_typed_user_text`: a `/skill` turn as typed (`/skill do X`); other text unchanged.
pub fn typed_user_text(content: &str) -> String {
    if skills_loaded_by_scaffold(content).is_empty() {
        return content.to_string();
    }
    let name = SKILL_NAME_RE
        .captures(content)
        .map(|c| c[1].trim().to_string())
        .unwrap_or_default();
    let label = if name.starts_with('/') {
        name.clone()
    } else {
        format!("/{name}")
    };
    if let Some(i) = content.find(SINGLE_SKILL_INSTRUCTION) {
        let rest = &content[i + SINGLE_SKILL_INSTRUCTION.len()..];
        let instr = rest
            .split("\n\n")
            .next()
            .unwrap_or_default()
            .split('\x1e')
            .next()
            .unwrap_or_default();
        let instr = instr.split_whitespace().collect::<Vec<_>>().join(" ");
        if !instr.is_empty() {
            return if name.is_empty() {
                instr
            } else {
                format!("{label} {instr}")
            };
        }
    }
    if name.is_empty() {
        String::new()
    } else {
        label
    }
}

pub fn skill_view_names_by_call_id(msgs: &[Message]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for m in msgs.iter().filter(|m| m.role == "assistant") {
        for tc in tool_calls(m) {
            let (name, args) = call_name_args(tc);
            if name == "skill_view"
                && let Some(Value::String(s)) = json_dict(&args).get("name")
                && !s.is_empty()
            {
                out.insert(call_id(tc), s.clone());
            }
        }
    }
    out
}

fn skill_view_failed(content: &str) -> bool {
    !result_failure_suffix(content).is_empty()
        || (content.starts_with("[skill_view] ")
            && content
                .split(" (")
                .next()
                .unwrap_or_default()
                .contains(" FAILED"))
}

/// `_collect_ghosted_skill_names`.
pub fn collect_ghosted_skill_names(turns: &[Message]) -> Vec<String> {
    let by_id = skill_view_names_by_call_id(turns);
    let mut names = Vec::new();
    for m in turns {
        let text = text_of(m);
        names.extend(extract_pruned_skill_names(&text));
        if m.role == "user" {
            if let Some(s) = str_content(m) {
                names.extend(skills_loaded_by_scaffold(s));
            }
        } else if m.role == "tool" {
            let failed = str_content(m).is_some_and(skill_view_failed);
            if !failed && !is_demoted_stub(&text) {
                names.push(
                    by_id
                        .get(m.tool_call_id.as_deref().unwrap_or_default())
                        .cloned()
                        .unwrap_or_default(),
                );
            }
        }
    }
    dedup(names.into_iter())
        .into_iter()
        .filter(|n| !n.is_empty())
        .collect()
}

/// `_reinject_pruned_skill_markers`.
pub fn reinject_pruned_skill_markers(summary: &str, names: &[String]) -> String {
    let missing: Vec<String> = names
        .iter()
        .map(|n| skill_pruned_marker(n))
        .filter(|m| !summary.contains(m.as_str()))
        .collect();
    if missing.is_empty() {
        return summary.to_string();
    }
    format!(
        "{summary}{}",
        redact(&format!(
            "\n\n{PRUNED_SKILLS_SECTION_HEADING}\n{}",
            missing.join("\n")
        ))
    )
}

fn skill_view_call_sites(msgs: &[Message]) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (i, m) in msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "assistant")
    {
        for tc in tool_calls(m) {
            let (name, args) = call_name_args(tc);
            if name == "skill_view"
                && let Some(Value::String(s)) = json_dict(&args).get("name")
                && !s.is_empty()
            {
                out.push((i, s.clone()));
            }
        }
    }
    out
}

/// `_collect_protected_skill_names`.
fn collect_protected_skill_names(msgs: &[Message], prune_boundary: usize) -> HashSet<String> {
    if msgs.is_empty() {
        return HashSet::new();
    }
    let recent_start = msgs.len().saturating_sub(SKILL_PRUNE_RECENT_WINDOW);
    let tail_users: Vec<String> = msgs[prune_boundary.min(msgs.len())..]
        .iter()
        .filter(|m| m.role == "user")
        .filter_map(|m| {
            str_content(m)
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
        })
        .collect();
    skill_view_call_sites(msgs)
        .into_iter()
        .filter(|(i, s)| {
            *i >= recent_start.min(prune_boundary)
                || tail_users.iter().any(|t| t.contains(&s.to_lowercase()))
        })
        .map(|(_, s)| s.to_lowercase())
        .collect()
}

// ── one-line tool result summaries ────────────────────────────────────────────────────────

fn str_arg(args: &Map<String, Value>, key: &str, default: &str) -> String {
    match args.get(key) {
        None | Some(Value::Null) => default.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => py_str(v),
    }
}

/// `args.get(key, default)` rendered with `str()`.
fn arg(args: &Map<String, Value>, key: &str, default: &str) -> String {
    match args.get(key) {
        None => default.to_string(),
        Some(v) => py_str(v),
    }
}

fn failure_suffix(reason: Option<&Value>, label: &str) -> String {
    let preview = match reason {
        None | Some(Value::Null) => String::new(),
        Some(v) if !hermes_core::config::truthy(v) => String::new(),
        Some(v) => head(
            &py_str(v).split_whitespace().collect::<Vec<_>>().join(" "),
            80,
        )
        .to_string(),
    };
    if preview.is_empty() {
        format!(" {label}")
    } else {
        format!(" {label}: {preview}")
    }
}

fn payload_failure_suffix(p: &Map<String, Value>) -> String {
    let error = p.get("error");
    if !error.is_some_and(hermes_core::config::truthy)
        && p.get("success") != Some(&Value::Bool(false))
    {
        return String::new();
    }
    failure_suffix(error, "FAILED")
}

/// `_result_failure_suffix`.
pub fn result_failure_suffix(content: &str) -> String {
    payload_failure_suffix(&json_dict(content))
}

fn terminal_stub(args: &Map<String, Value>, content: &str, mut line_count: usize) -> String {
    let cmd = str_arg(args, "command", "")
        .lines()
        .collect::<Vec<_>>()
        .join(" ");
    let cmd = if clen(&cmd) <= 80 {
        cmd
    } else {
        format!("{}...", head(&cmd, 77))
    };
    static EXIT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#""exit_code"\s*:\s*(-?\d+)"#).unwrap());
    let exit = EXIT
        .captures(content)
        .map_or("?".to_string(), |c| c[1].to_string());
    let output = json_dict(content)
        .get("output")
        .and_then(Value::as_str)
        .map(str::to_string);
    let lines: Vec<&str> = output
        .as_deref()
        .map(|o| o.lines().collect())
        .unwrap_or_default();
    if output.is_some() {
        line_count = lines.len();
    }
    let mut stub = format!(
        "[terminal] ran `{cmd}` -> exit {exit}, {line_count} {} output",
        if line_count == 1 { "line" } else { "lines" }
    );
    let last = lines
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let room =
        120i64.min(PRUNE_MIN_CHARS as i64 - 1 - clen(&stub) as i64 - clen(" | last: ") as i64);
    if exit != "?" && exit != "0" && !last.is_empty() && room >= 20 {
        stub.push_str(&format!(" | last: {}", head(last, room as usize)));
    }
    stub
}

fn stub_arguments(args: &Map<String, Value>) -> String {
    let mut result = String::new();
    for (k, v) in args {
        let preview = py_str(v).lines().collect::<Vec<_>>().join(" ");
        result.push_str(&format!(" {k}={}", head(&preview, 40)));
        if clen(&result) >= 120 {
            return head(&result, 120).to_string();
        }
    }
    result
}

fn tool_output_text(tool: &str, content: &str) -> String {
    if !matches!(tool, "terminal" | "execute_code") || !content.trim_start().starts_with('{') {
        return content.to_string();
    }
    let Ok(Value::Object(p)) = serde_json::from_str::<Value>(content) else {
        return content.to_string();
    };
    let parts: Vec<&str> = ["output", "stdout", "result", "text"]
        .iter()
        .filter_map(|k| p.get(*k)?.as_str())
        .collect();
    if parts.is_empty() {
        content.to_string()
    } else {
        parts.join("\n")
    }
}

fn refused_summary(tool: &str, args: &Map<String, Value>, content: &str) -> Option<String> {
    let p = json_dict(content);
    let status = p.get("status").and_then(Value::as_str);
    let mut error = p
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if error.is_empty() && content.trim_start().starts_with("BLOCKED") {
        error = content.trim().to_string();
    }
    let outcome = if status == Some("pending_approval") {
        "awaiting the user's approval, not run".to_string()
    } else if !error.is_empty()
        && (status == Some("blocked") || error.trim_start().starts_with("BLOCKED"))
    {
        let mut o = "BLOCKED, not run".to_string();
        if error.contains("NOT consented") {
            o.push_str(
                "; the user did NOT consent, do not retry or reach the same outcome another way",
            );
        }
        o
    } else {
        return None;
    };
    let mut target = str_arg(args, "command", "");
    if target.is_empty() {
        target = str_arg(args, "path", "");
    }
    let target = if target.is_empty() {
        String::new()
    } else if clen(&target) <= 60 {
        format!(" `{target}`")
    } else {
        format!(" `{}...`", head(&target, 57))
    };
    Some(head(&format!("[{tool}]{target} {outcome}"), PRUNE_MIN_CHARS - 1).to_string())
}

fn clarify_summary(content: &str) -> String {
    let p = json_dict(content);
    let responses = match p.get("responses") {
        Some(Value::Array(r)) => r.clone(),
        _ if p.contains_key("user_response") => vec![Value::Object(p.clone())],
        _ => vec![],
    };
    let mut answers: Vec<String> = Vec::new();
    for e in &responses {
        let Some(e) = e.as_object() else { continue };
        let legacy = !e.contains_key("status");
        if e.get("status").and_then(Value::as_str) == Some("answered")
            || (legacy && e.contains_key("user_response"))
        {
            let values: Vec<Value> = match e.get("user_response") {
                Some(Value::Array(a)) => a.clone(),
                Some(v) => vec![v.clone()],
                None => vec![Value::Null],
            };
            for v in values {
                if let Value::String(s) = v
                    && !s.is_empty()
                    && !(legacy && is_clarify_non_response(&s))
                {
                    answers.push(s);
                }
            }
        }
    }
    if answers.is_empty() {
        return "[clarify] asked user a question".into();
    }
    let ser = if answers.len() == 1 {
        hermes_core::pyjson::dumps(
            &Value::String(answers.remove(0)),
            hermes_core::pyjson::Style::UNICODE,
        )
    } else {
        hermes_core::pyjson::dumps(
            &Value::Array(answers.into_iter().map(Value::String).collect()),
            hermes_core::pyjson::Style::UNICODE,
        )
    };
    elide(
        &format!("[clarify] user responded: {ser}"),
        PRUNE_MIN_CHARS - 1,
    )
}

// ponytail: comma-split multi-select legacy notices are not re-joined; whole-item notices are dropped.
fn is_clarify_non_response(s: &str) -> bool {
    let t = s.trim();
    t == "The user cancelled. Use your best judgement to proceed."
        || [
            "The user did not provide a response",
            "[user did not respond",
            "[clarify prompt could not be delivered",
            "[oneshot mode:",
            "[single-query mode: no user available to answer ",
        ]
        .iter()
        .any(|p| t.starts_with(p))
}

/// `_summarize_tool_result`: a one-line stub of a call and its result.
pub fn summarize_tool_result(tool: &str, raw_args: &str, content: &str) -> String {
    let args = json_dict(raw_args);
    if let Some(r) = refused_summary(tool, &args, content) {
        return r;
    }
    let n = clen(content);
    let len = hermes_core::group_thousands(n as i64);
    let out_text = tool_output_text(tool, content);
    let lines = if out_text.trim().is_empty() {
        0
    } else {
        out_text.matches('\n').count() + 1
    };
    let fail = || result_failure_suffix(content);
    match tool {
        "terminal" => terminal_stub(&args, content, lines),
        "read_file" => format!(
            "[read_file] read {} from line {} ({len} chars){}",
            arg(&args, "path", "?"),
            arg(&args, "offset", "1"),
            fail()
        ),
        "write_file" => {
            let f = fail();
            if !f.is_empty() {
                return format!("[write_file] {}{f}", arg(&args, "path", "?"));
            }
            let written = if args.get("content").is_some_and(hermes_core::config::truthy) {
                (str_arg(&args, "content", "").matches('\n').count() + 1).to_string()
            } else {
                "?".into()
            };
            format!(
                "[write_file] wrote to {} ({written} lines)",
                arg(&args, "path", "?")
            )
        }
        "search_files" => {
            static TC: LazyLock<regex::Regex> =
                LazyLock::new(|| regex::Regex::new(r#""total_count"\s*:\s*(\d+)"#).unwrap());
            let count = TC
                .captures(content)
                .map_or("?".into(), |c| c[1].to_string());
            format!(
                "[search_files] {} search for '{}' in {} -> {count} matches",
                arg(&args, "target", "content"),
                arg(&args, "pattern", "?"),
                arg(&args, "path", ".")
            )
        }
        "patch" => {
            let body = args
                .get("patch")
                .and_then(Value::as_str)
                .is_some_and(|b| !b.trim().is_empty());
            let replace = args.get("path").is_some_and(hermes_core::config::truthy)
                || args
                    .get("old_string")
                    .is_some_and(hermes_core::config::truthy);
            let shape = if body != replace {
                if body { "patch" } else { "replace" }
            } else if body {
                match args.get("mode").and_then(Value::as_str) {
                    Some("patch") => "patch",
                    _ => "replace",
                }
            } else {
                "replace"
            };
            format!(
                "[patch] {shape} in {} ({len} chars result){}",
                arg(&args, "path", "?"),
                fail()
            )
        }
        "browser_navigate" | "browser_click" | "browser_snapshot" | "browser_type"
        | "browser_scroll" | "browser_vision" => {
            let url = arg(&args, "url", "");
            let r = arg(&args, "ref", "");
            let detail = if !url.is_empty() {
                format!(" {url}")
            } else if !r.is_empty() {
                format!(" ref={r}")
            } else {
                String::new()
            };
            format!("[{tool}]{detail} ({len} chars){}", fail())
        }
        "web_search" => format!(
            "[web_search] query='{}' ({len} chars result){}",
            arg(&args, "query", "?"),
            fail()
        ),
        "web_extract" => {
            let urls = args.get("urls").and_then(Value::as_array);
            let mut first = match urls.and_then(|u| u.first()) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Object(o)) => o
                    .get("url")
                    .or_else(|| o.get("href"))
                    .filter(|v| hermes_core::config::truthy(v))
                    .map_or("?".into(), py_str),
                _ => "?".into(),
            };
            if let Some(u) = urls.filter(|u| u.len() > 1) {
                first.push_str(&format!(" (+{} more)", u.len() - 1));
            }
            format!("[web_extract] {first} ({len} chars){}", fail())
        }
        "delegate_task" => {
            let tasks = args
                .get("tasks")
                .and_then(Value::as_array)
                .filter(|t| !t.is_empty());
            let first = tasks
                .and_then(|t| t[0].as_object())
                .cloned()
                .unwrap_or_default();
            let goal = str_arg(if tasks.is_some() { &first } else { &args }, "goal", "")
                .lines()
                .collect::<Vec<_>>()
                .join(" ");
            let goal = if clen(&goal) <= 60 {
                goal
            } else {
                format!("{}...", head(&goal, 57))
            };
            let detail = match tasks {
                Some(t) => format!("{} tasks, first: '{goal}'", t.len()),
                None => format!("'{goal}'"),
            };
            format!("[delegate_task] {detail} ({len} chars result){}", fail())
        }
        "execute_code" => {
            let code = str_arg(&args, "code", "");
            let preview = format!(
                "{}{}",
                head(&code, 60).replace('\n', " "),
                if clen(&code) > 60 { "..." } else { "" }
            );
            format!("[execute_code] `{preview}` ({lines} lines output)")
        }
        "skill_view" => {
            let skill = arg(&args, "name", "?");
            let mut failed = fail();
            if failed.is_empty() && skill_view_failed(content) {
                failed = " FAILED".into();
            }
            let keep = if is_summary_stub(content) {
                content.contains(SKILL_PRUNED_MARKER_PREFIX)
            } else {
                failed.is_empty()
            };
            let marker = if skill != "?" && keep {
                format!(" {}", skill_pruned_marker(&skill))
            } else {
                String::new()
            };
            format!("[skill_view] name={skill}{failed} ({len} chars){marker}")
        }
        "skills_list" => {
            let cat = str_arg(&args, "category", "");
            let scope = if cat.is_empty() {
                String::new()
            } else {
                format!(" category={cat}")
            };
            let listed = match json_dict(content).get("count") {
                Some(Value::Number(c)) if c.is_i64() => format!(" {c} skills"),
                _ => String::new(),
            };
            format!("[skills_list]{scope}{listed}{} ({len} chars)", fail())
        }
        "skill_manage" => {
            let summary = match args
                .get("operations")
                .and_then(Value::as_array)
                .filter(|o| !o.is_empty())
            {
                Some(ops) => {
                    let rendered: Vec<String> = ops
                        .iter()
                        .filter_map(Value::as_object)
                        .map(|op| {
                            format!(
                                "{} {}",
                                str_arg(op, "action", "?"),
                                str_arg(op, "name", "?")
                            )
                        })
                        .collect();
                    let mut s = format!(
                        "[skill_manage] {}",
                        rendered
                            .iter()
                            .take(3)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("; ")
                    );
                    if ops.len() > 3 {
                        s.push_str(&format!(" (+{} more)", ops.len() - 3));
                    }
                    s
                }
                None => format!(
                    "[skill_manage] {} {}",
                    str_arg(&args, "action", "?"),
                    str_arg(&args, "name", "?")
                ),
            };
            format!("{summary}{} ({len} chars)", fail())
        }
        "vision_analyze" => {
            format!(
                "[vision_analyze] '{}' ({len} chars){}",
                head(&str_arg(&args, "question", ""), 50),
                fail()
            )
        }
        "memory" => format!(
            "[memory] {} on {}{}",
            arg(&args, "action", "?"),
            arg(&args, "target", "?"),
            fail()
        ),
        "todo_list" => "[todo] updated task list".into(),
        "clarify" => clarify_summary(content),
        "text_to_speech" => format!("[text_to_speech] generated audio ({len} chars){}", fail()),
        "cronjob_manage" => {
            let p = json_dict(content);
            let mut suffix = payload_failure_suffix(&p);
            if suffix.is_empty() {
                let job = p
                    .get("job")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let error = job.get("execution_error");
                let skipped = job.get("execution_skipped");
                if error.is_some_and(|e| !e.is_null())
                    || (skipped.is_none_or(Value::is_null)
                        && job.get("execution_success") == Some(&Value::Bool(false)))
                {
                    suffix = failure_suffix(error, "FAILED");
                } else if skipped.is_some_and(|s| !s.is_null()) {
                    suffix = failure_suffix(skipped, "SKIPPED");
                }
            }
            format!("[cronjob] {}{suffix}", arg(&args, "action", "?"))
        }
        "process_manage" => {
            let p = json_dict(content);
            let mut suffix = payload_failure_suffix(&p);
            if suffix.is_empty()
                && let Some(code) = p.get("exit_code").and_then(Value::as_i64)
                && code != 0
                && p.get("completion_reason").and_then(Value::as_str) != Some("killed")
            {
                suffix =
                    failure_suffix(Some(&Value::String(format!("exit code {code}"))), "FAILED");
            }
            format!(
                "[process] {} session={}{suffix}",
                arg(&args, "action", "?"),
                arg(&args, "session_id", "?")
            )
        }
        _ => format!(
            "[{tool}]{} ({len} chars result){}",
            stub_arguments(&args),
            fail()
        ),
    }
}

// ── stubs ─────────────────────────────────────────────────────────────────────────────────

static DEMOTED_STUB_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"^\[[^\s\]]* output demoted at compaction — [\d,]+ chars preserved in session history\.",
    )
    .unwrap()
});

/// `is_demoted_stub`.
// ponytail: archive pointers (`tools/results.py` offload) are not produced here, so only lean stubs match.
pub fn is_demoted_stub(content: &str) -> bool {
    clen(content) < 1_000 && DEMOTED_STUB_RE.is_match(content)
}

fn without_skill_safety_rule(content: &str) -> String {
    content.replace(&format!("\n\n{SKILL_SAFETY_RULE}"), "")
}

/// `_is_summary_stub`.
pub fn is_summary_stub(content: &str) -> bool {
    let s = without_skill_safety_rule(content);
    (s.starts_with('[')
        && (s.contains(" chars)") || s.contains(" chars result)"))
        && clen(&s) < 400)
        || is_demoted_stub(&s)
}

fn is_demotable_text(content: &str, min: usize) -> bool {
    clen(content) > min
        && content != PRUNED_TOOL_PLACEHOLDER
        && !content.starts_with("[Duplicate tool output")
        && !content.starts_with("[screenshot removed")
        && !is_summary_stub(content)
}

fn lean_recovery_stub(tool: &str, len: usize, session_id: &str) -> String {
    let hint = if session_id.is_empty() {
        String::new()
    } else {
        format!(
            " Recover with session_search(query=..., session_id='{session_id}', role_filter='tool', detail='full')"
        )
    };
    format!(
        "[{} output demoted at compaction — {} chars preserved in session history.{hint}]",
        if tool.is_empty() { "tool" } else { tool },
        hermes_core::group_thousands(len as i64)
    )
}

/// `demote_stale_tail_tools`: lean mode demotes tail tool results older than the newest 6 rounds.
pub fn demote_stale_tail_tools(msgs: &mut [Message], tail_start: usize, session_id: &str) -> usize {
    let mut rounds = 0;
    let mut prev: Option<usize> = None;
    let mut protected = HashSet::new();
    for i in (tail_start..msgs.len())
        .rev()
        .filter(|i| msgs[*i].role == "tool")
    {
        if prev.is_none_or(|p| p - i > 1) {
            rounds += 1;
        }
        prev = Some(i);
        if rounds > LEAN_TAIL_KEEP_TOOL_ROUNDS {
            break;
        }
        protected.insert(i);
    }
    let mut skills: Option<HashMap<String, String>> = None;
    let mut demoted = 0;
    for i in tail_start..msgs.len() {
        let m = &msgs[i];
        let Some(content) = str_content(m) else {
            continue;
        };
        if m.role != "tool" || protected.contains(&i) {
            continue;
        }
        if clen(content) < LEAN_TAIL_DEMOTE_MIN_CHARS
            || content.contains(SKILL_PRUNED_MARKER_PREFIX)
            || is_summary_stub(content)
        {
            continue;
        }
        let tool = m
            .extra
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut stub = lean_recovery_stub(tool, clen(content), session_id);
        let skills = skills.get_or_insert_with(|| skill_view_names_by_call_id(msgs));
        if let Some(skill) = skills.get(m.tool_call_id.as_deref().unwrap_or_default())
            && result_failure_suffix(content).is_empty()
        {
            stub = format!("{stub} {}", skill_pruned_marker(skill));
        }
        rewrite(&mut msgs[i], Value::String(stub));
        demoted += 1;
    }
    demoted
}

/// `_rewritten`: new content, stale `api_content` sidecar dropped.
pub fn rewrite(m: &mut Message, content: Value) {
    m.content = Some(content);
    m.extra.remove("api_content");
}

// ── images ────────────────────────────────────────────────────────────────────────────────

fn tool_result_parts(content: Option<&Value>) -> Option<&Value> {
    match content {
        Some(Value::Object(o))
            if o.get("_multimodal")
                .is_some_and(hermes_core::config::truthy) =>
        {
            o.get("content")
        }
        c => c,
    }
}

pub fn content_has_images(content: Option<&Value>) -> bool {
    matches!(content, Some(Value::Array(p)) if p.iter().any(is_image_part))
}

fn replace_image_parts(content: Option<&Value>, placeholder: &str) -> Option<Value> {
    let Some(Value::Array(parts)) = content else {
        return None;
    };
    if !parts.iter().any(is_image_part) {
        return None;
    }
    Some(Value::Array(
        parts
            .iter()
            .map(|p| {
                if is_image_part(p) {
                    serde_json::json!({"type": "text", "text": placeholder})
                } else {
                    p.clone()
                }
            })
            .collect(),
    ))
}

/// `_strip_images_from_tool_msg`: true when rewritten.
fn strip_images_from_tool_msg(m: &mut Message) -> bool {
    if let Some(Value::Object(o)) = &m.content
        && o.get("_multimodal")
            .is_some_and(hermes_core::config::truthy)
    {
        let summary = o
            .get("text_summary")
            .filter(|v| hermes_core::config::truthy(v))
            .map_or("[screenshot removed to save context]".to_string(), py_str);
        rewrite(
            m,
            Value::String(format!("[screenshot removed] {}", head(&summary, 200))),
        );
        return true;
    }
    match replace_image_parts(m.content.as_ref(), "[screenshot removed to save context]") {
        Some(c) => {
            rewrite(m, c);
            true
        }
        None => false,
    }
}

/// `_retire_stale_tool_result_images`: keep the newest 3 image-bearing tool results.
fn retire_stale_tool_images(msgs: &mut [Message], spared: &std::ops::Range<usize>) -> usize {
    let (mut seen, mut pruned) = (0, 0);
    for i in (0..msgs.len()).rev() {
        if msgs[i].role != "tool"
            || !content_has_images(tool_result_parts(msgs[i].content.as_ref()))
        {
            continue;
        }
        seen += 1;
        if seen <= MAX_KEEP_TOOL_IMAGES || spared.contains(&i) {
            continue;
        }
        pruned += strip_images_from_tool_msg(&mut msgs[i]) as usize;
    }
    pruned
}

/// `_strip_historical_media`.
pub fn strip_historical_media(msgs: &mut [Message], spared: &std::ops::Range<usize>) {
    let newest = |role: &str, f: &dyn Fn(Option<&Value>) -> bool| -> i64 {
        msgs.iter()
            .enumerate()
            .filter(|(_, m)| m.role == role && f(m.content.as_ref()))
            .map(|(i, _)| i as i64)
            .max()
            .unwrap_or(-1)
    };
    let anchor = newest("user", &content_has_images);
    let tool_anchor = newest("tool", &|c| content_has_images(tool_result_parts(c)));
    if anchor <= 0 && tool_anchor < 0 {
        return;
    }
    for (i, m) in msgs.iter_mut().enumerate() {
        let ii = i as i64;
        let stale = !spared.contains(&i)
            && ((0 < anchor && ii < anchor)
                || (anchor == 0 && i == 0 && tool_anchor > 0)
                || (m.role == "tool" && ii != tool_anchor));
        if !stale {
            continue;
        }
        if m.role == "tool"
            && matches!(&m.content, Some(Value::Object(o)) if o.get("_multimodal").is_some_and(hermes_core::config::truthy))
        {
            if content_has_images(tool_result_parts(m.content.as_ref())) {
                strip_images_from_tool_msg(m);
            }
            continue;
        }
        if let Some(c) = replace_image_parts(
            m.content.as_ref(),
            "[Attached image — stripped after compression]",
        ) {
            rewrite(m, c);
        }
    }
}

// ── pruning passes ────────────────────────────────────────────────────────────────────────

/// `_dedupe_tool_results`: keep the newest copy of identical tool results.
fn dedupe_tool_results(msgs: &mut [Message]) -> usize {
    let mut seen = HashSet::new();
    let mut pruned = 0;
    for m in msgs.iter_mut().rev() {
        let Some(content) =
            str_content(m).filter(|c| m.role == "tool" && clen(c) >= PRUNE_MIN_CHARS)
        else {
            continue;
        };
        if !seen.insert(content.to_string()) {
            m.content = Some(Value::String(DUPLICATE_TOOL_OUTPUT.into()));
            pruned += 1;
        }
    }
    pruned
}

/// `_demote_tool_result_at`; `protected` = lower-cased skills whose bodies survive (`None` overrides).
pub fn demote_tool_result_at(
    msgs: &mut [Message],
    i: usize,
    calls: &CallMap,
    min: usize,
    protected: Option<&HashSet<String>>,
) -> bool {
    let m = &msgs[i];
    if m.role != "tool" {
        return false;
    }
    match &m.content {
        Some(Value::Array(_)) => return strip_images_from_tool_msg(&mut msgs[i]),
        Some(Value::Object(o))
            if o.get("_multimodal")
                .is_some_and(hermes_core::config::truthy) =>
        {
            return strip_images_from_tool_msg(&mut msgs[i]);
        }
        _ => {}
    }
    let Some(content) = str_content(m).filter(|c| is_demotable_text(c, min)) else {
        return false;
    };
    let (name, args) = calls
        .get(m.tool_call_id.as_deref().unwrap_or_default())
        .cloned()
        .unwrap_or(("unknown".into(), String::new()));
    if let Some(p) = protected
        && name == "skill_view"
        && let Some(Value::String(s)) = json_dict(&args).get("name")
        && !s.is_empty()
        && p.contains(&s.to_lowercase())
    {
        return false;
    }
    let stub = summarize_tool_result(&name, &args, content);
    msgs[i].content = Some(Value::String(stub));
    true
}

/// `unread_excerpt_stub`.
fn unread_excerpt_stub(tool: &str, args: &str, content: &str) -> String {
    let summary = summarize_tool_result(tool, args, content);
    let out = tool_output_text(tool, content);
    if clen(&out) <= UNREAD_STUB_EXCERPT_CHARS * 2 {
        return summary;
    }
    format!(
        "{summary} — the full output was demoted unread; its first {n} and last {n} chars follow. Re-read the rest from the source (or page it with a narrower command) rather than re-running this call.\n--- begin excerpt ---\n{}\n--- end of head / start of tail ---\n{}\n--- end excerpt ---",
        head(&out, UNREAD_STUB_EXCERPT_CHARS),
        tail(&out, UNREAD_STUB_EXCERPT_CHARS),
        n = hermes_core::group_thousands(UNREAD_STUB_EXCERPT_CHARS as i64)
    )
}

/// `_demote_unread_at`.
fn demote_unread_at(
    msgs: &mut [Message],
    i: usize,
    calls: &CallMap,
    min: usize,
    protected: Option<&HashSet<String>>,
) -> bool {
    if msgs[i]
        .extra
        .get("display_metadata")
        .and_then(|d| d.get("unread_excerpt"))
        .is_some_and(|v| v == &Value::Bool(true))
    {
        return false;
    }
    if msgs[i].role == "tool"
        && let Some(content) = str_content(&msgs[i]).filter(|c| is_demotable_text(c, min))
    {
        let (name, args) = calls
            .get(msgs[i].tool_call_id.as_deref().unwrap_or_default())
            .cloned()
            .unwrap_or(("unknown".into(), String::new()));
        let skill_protected = protected.is_some_and(|p| {
            name == "skill_view"
                && json_dict(&args)
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|s| p.contains(&s.to_lowercase()))
        });
        let excerpt = unread_excerpt_stub(&name, &args, content);
        if !skill_protected && clen(&excerpt) < clen(content) {
            msgs[i].content = Some(Value::String(excerpt));
            let mut meta = msgs[i]
                .extra
                .get("display_metadata")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            meta.insert("unread_excerpt".into(), Value::Bool(true));
            msgs[i]
                .extra
                .insert("display_metadata".into(), Value::Object(meta));
            return true;
        }
    }
    demote_tool_result_at(msgs, i, calls, min, protected)
}

/// `_pending_tool_round`: the trailing tool results no assistant row answered yet.
pub fn pending_tool_round(msgs: &[Message]) -> std::ops::Range<usize> {
    let mut end = msgs.len();
    while end > 0 && !matches!(msgs[end - 1].role.as_str(), "assistant" | "tool") {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && msgs[start - 1].role == "tool" {
        start -= 1;
    }
    start..end
}

/// Inputs of `_prune_old_tool_results` that come from the compressor.
pub struct PruneCtx<'a> {
    pub protect_tail_count: usize,
    pub protect_tail_tokens: usize,
    pub soft_ceiling: usize,
    pub spared: std::ops::Range<usize>,
    /// Tail-walk price per row.
    pub price: &'a dyn Fn(&[Message], usize) -> usize,
    /// `_prune_boundary`.
    pub boundary: &'a dyn Fn(&[Message]) -> usize,
}

/// `_prune_old_tool_results`: returns the pruned count; rewrites `msgs` in place.
pub fn prune_old_tool_results(msgs: &mut [Message], cx: &PruneCtx<'_>) -> usize {
    if msgs.is_empty() {
        return 0;
    }
    let calls = calls_by_id(msgs);
    let mut boundary = (cx.boundary)(msgs);
    if !cx.spared.is_empty() {
        boundary = boundary.min(cx.spared.start);
    }
    let mut pruned = dedupe_tool_results(msgs);
    let protected = collect_protected_skill_names(msgs, boundary);
    let unread = pending_tool_round(msgs);
    for i in 0..boundary.min(msgs.len()) {
        pruned += if unread.contains(&i) {
            demote_unread_at(msgs, i, &calls, PRUNE_MIN_CHARS, Some(&protected))
        } else {
            demote_tool_result_at(msgs, i, &calls, PRUNE_MIN_CHARS, Some(&protected))
        } as usize;
    }
    pruned += retire_stale_tool_images(msgs, &cx.spared);
    if cx.protect_tail_tokens > 0 {
        pruned += pressure_demote_tail(msgs, boundary, &calls, cx);
    }
    pruned
}

/// `_pressure_demote_tail` (pass 4).
fn pressure_demote_tail(
    msgs: &mut [Message],
    boundary: usize,
    calls: &CallMap,
    cx: &PruneCtx<'_>,
) -> usize {
    let n = msgs.len();
    let demote_end = n - PRESSURE_KEEP_RECENT_MESSAGES.min(n);
    let start = boundary;
    let pending = pending_tool_round(msgs);
    let region = |msgs: &[Message]| {
        (start..msgs.len())
            .map(|i| (cx.price)(msgs, i))
            .sum::<usize>()
    };
    if demote_end <= boundary || region(msgs) <= cx.soft_ceiling {
        return 0;
    }
    let mut demoted = 0;
    let mut shrink = |msgs: &mut [Message], i: usize| {
        if cx.spared.contains(&i) {
            return;
        }
        demoted += if pending.contains(&i) {
            demote_unread_at(msgs, i, calls, PRUNE_MIN_CHARS, None)
        } else {
            demote_tool_result_at(msgs, i, calls, PRUNE_MIN_CHARS, None)
        } as usize;
    };
    for i in start..demote_end {
        shrink(msgs, i);
        if region(msgs) <= cx.soft_ceiling {
            break;
        }
    }
    if region(msgs) > cx.soft_ceiling {
        let last_tool = (0..n).rev().find(|i| msgs[*i].role == "tool");
        for i in (start..n).filter(|i| Some(*i) != last_tool) {
            shrink(msgs, i);
        }
        if let Some(lt) = last_tool
            && lt >= boundary
            && region(msgs) > cx.soft_ceiling
        {
            shrink(msgs, lt);
        }
    }
    demoted
}
