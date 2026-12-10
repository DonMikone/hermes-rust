//! Pre-gate floors: decisions that never reach a prompt (`approval/floors.py`).

use super::context;
use super::detection::ansi_c::expand_ansi_c_quotes;
use super::detection::budget;
use super::detection::deny_projection::deny_projection_variants;
use super::detection::fnmatch::fnmatchcase;
use super::detection::patterns::{
    Capped, FALLBACK_MATCH_SUFFIX, MALFORMED_EXEC_DESCRIPTION, PARSER_LIMIT_DESCRIPTION,
    command_detection_variants,
};
use super::detection::shlex;
use super::pyre::Re;
use crate::ToolCtx;
use serde_json::{Map, Value, json};
use std::path::Path;
use std::sync::LazyLock;

pub const POLICY_UNVERIFIED_DESCRIPTION: &str =
    "approvals.deny rules could not be read (config.yaml is unreadable or invalid)";

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// The matching `approvals.deny` glob, the parser-limit description when the command could not be
/// read in full, or the policy-unverified description.
pub fn match_user_deny_rule(ctx: &ToolCtx, command: &str) -> Option<String> {
    if context::deny_rules_unverifiable(ctx) {
        return Some(POLICY_UNVERIFIED_DESCRIPTION.into());
    }
    let globs: Vec<String> = match context::approvals(ctx).get("deny") {
        None | Some(Value::Null) => return None,
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) if s.is_empty() => return None,
        Some(Value::Bool(false)) => return None,
        Some(Value::String(s)) => s
            .chars()
            .map(|c| c.to_string())
            .filter(|c| !c.trim().is_empty())
            .collect(),
        Some(_) => return Some(POLICY_UNVERIFIED_DESCRIPTION.into()),
    };
    if globs.is_empty() {
        return None;
    }
    let lowered: Vec<String> = globs.iter().map(|g| g.to_lowercase()).collect();
    let mut capped = Capped::on();
    for walk in 0..2 {
        let (hit, tripped) = budget::with_budget(command, || {
            let mut hit: Option<String> = None;
            let mut check = |variant: String| -> bool {
                if budget::tripped() {
                    return true;
                }
                let cand = super::detection::pystr::strip(&variant.to_lowercase()).to_string();
                if let Some(i) = lowered.iter().position(|g| fnmatchcase(&cand, g)) {
                    hit = Some(globs[i].clone());
                    return true;
                }
                false
            };
            if walk == 0 {
                command_detection_variants(command, 0, &mut capped, true, &mut check);
            } else {
                deny_projection_variants(command, &mut capped, &mut check);
            }
            hit
        });
        if tripped {
            return Some(PARSER_LIMIT_DESCRIPTION.into());
        }
        if hit.is_some() {
            return hit;
        }
    }
    capped.any().then(|| PARSER_LIMIT_DESCRIPTION.into())
}

/// Block result for an `approvals.deny` match (or an unreadable command / policy).
pub fn user_deny_block_result(pattern: &str) -> Map<String, Value> {
    let message = if pattern == PARSER_LIMIT_DESCRIPTION {
        "BLOCKED: this command is too deeply nested or too large for the approvals.deny rules to be checked against all of it, so it cannot be executed via the agent — not even with --yolo, /yolo, or approvals.mode=off. Do NOT retry or rephrase it: run smaller, simpler commands.".to_string()
    } else if pattern == POLICY_UNVERIFIED_DESCRIPTION {
        "BLOCKED: the user's approvals.deny rules could not be read because config.yaml is unreadable, has a formatting error, or its approvals section is malformed, so no command can be checked against them — not even with --yolo, /yolo, or approvals.mode=off. Do NOT retry: ask the user to repair config.yaml (`hermes config check`).".to_string()
    } else {
        format!(
            "BLOCKED: this command matches the user-defined deny rule '{pattern}' (approvals.deny in config.yaml). It cannot be executed via the agent — not even with --yolo, /yolo, or approvals.mode=off. Do NOT retry or rephrase this command; the user has explicitly forbidden it."
        )
    };
    obj(json!({"approved": false, "user_deny": true, "message": message}))
}

fn save_blocked_payload(home: &Path, command: &str) -> Option<String> {
    let dir = home.join("cache").join("blocked-scripts");
    std::fs::create_dir_all(&dir).ok()?;
    let cutoff =
        std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(7 * 86400));
    if let (Ok(entries), Some(cutoff)) = (std::fs::read_dir(&dir), cutoff) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|m| m < cutoff);
            if name.starts_with("blocked-") && name.ends_with(".sh") && old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = dir.join(format!("blocked-{ts}-{}.sh", &id[..8]));
    let body = format!(
        "#!/usr/bin/env bash\n# Auto-saved by Hermes: this command exceeded the inline command\n# parser limit and was blocked from direct execution. The approval\n# guard has not read it: review all of it before running it yourself.\n{command}{}",
        if command.ends_with('\n') { "" } else { "\n" }
    );
    std::fs::write(&path, body).ok()?;
    Some(path.to_string_lossy().into_owned())
}

const RECOVERY_PREFIX: &str = " RECOVERY: this block fires on oversized or too deeply nested inline command payloads (heredocs, giant one-liners), not on the operation itself. ";
const RECOVERY_STEPS: &str = "Split the work into smaller commands the guard can read, or ask the user to run it themselves. Do not run the payload from a file to get around this check, and do not retry inline.";

/// Block result for a hardline match.
pub fn hardline_block_result(home: &Path, description: &str, command: &str) -> Map<String, Value> {
    let mut message = format!(
        "BLOCKED (hardline): {description}. This command is on the unconditional blocklist and cannot be executed via the agent — not even with --yolo, /yolo, approvals.mode=off, or cron approve mode. If you genuinely need to run it, run it yourself in a terminal outside the agent."
    );
    if description == PARSER_LIMIT_DESCRIPTION
        || description == MALFORMED_EXEC_DESCRIPTION
        || description.ends_with(FALLBACK_MATCH_SUFFIX)
    {
        let saved = if command.is_empty() {
            None
        } else {
            save_blocked_payload(home, command)
        };
        message.push_str(RECOVERY_PREFIX);
        if let Some(p) = saved {
            message.push_str(&format!(
                "Your command was saved to {p} for the user to review. "
            ));
        }
        message.push_str(RECOVERY_STEPS);
    }
    obj(json!({"approved": false, "hardline": true, "message": message}))
}

/// Block result for the sudo stdin guard.
pub fn sudo_stdin_block_result(description: &str) -> Map<String, Value> {
    obj(json!({"approved": false, "message": format!(
        "BLOCKED: {description}. Do not pipe passwords to 'sudo -S' — this is a brute-force attack vector. Set SUDO_PASSWORD in your .env file if the agent needs passwordless sudo, or run the sudo command manually in your own terminal."
    )}))
}

const SHELL_CONTROL_CHARS: &str = "\n\r;&|<>`$()";
static REINTERPRETED_ARGUMENT_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("floors._REINTERPRETED_ARGUMENT_RE"));
static ASSIGNMENT_WORD_RE: LazyLock<Re> = LazyLock::new(|| Re::table("floors._ASSIGNMENT_WORD_RE"));
static SUBSCRIPT_ASSIGNMENT_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("floors._SUBSCRIPT_ASSIGNMENT_RE"));

fn subscript_builtin(word: &str) -> Option<Option<&'static str>> {
    match word {
        "test" | "[" | "printf" => Some(Some("-v")),
        "[[" | "unset" | "read" | "declare" | "typeset" | "local" | "let" => Some(None),
        _ => None,
    }
}

fn evaluates_quoted_subscript(command: &str) -> bool {
    let Some(mut words) = shlex::split(&command.replace("\\\n", "")) else {
        return true;
    };
    while let Some(word) = words.first().cloned() {
        if SUBSCRIPT_ASSIGNMENT_RE.match_end(&word, 0).is_some() {
            return true;
        }
        if matches!(word.as_str(), "builtin" | "command" | "time" | "!") {
            words.remove(0);
            while word != "!" && words.first().is_some_and(|w| w.starts_with('-')) {
                words.remove(0);
            }
        } else if ASSIGNMENT_WORD_RE.match_end(&word, 0).is_some() {
            words.remove(0);
        } else {
            break;
        }
    }
    let Some(first) = words.first() else {
        return false;
    };
    match subscript_builtin(first) {
        None => false,
        Some(None) => true,
        Some(Some(req)) => words[1..]
            .iter()
            .any(|w| w.starts_with(req) || fnmatchcase(req, w)),
    }
}

/// A command too compound for the allowlist shortcut (quote-aware).
pub fn has_allowlist_shell_operator(command: &str) -> bool {
    let command = expand_ansi_c_quotes(command);
    let c: Vec<char> = command.chars().collect();
    let mut quote: Option<char> = None;
    let mut reinterpretable = false;
    let mut param_expansion = false;
    let test_v = evaluates_quoted_subscript(&command);
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch == '\\' && quote != Some('\'') {
            if c.get(i + 1)
                .is_some_and(|n| SHELL_CONTROL_CHARS.contains(*n))
            {
                reinterpretable = true;
            }
            i += 2;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if q == '"' && (ch == '`' || ch == '$') {
                return true;
            } else if SHELL_CONTROL_CHARS.contains(ch) {
                reinterpretable = true;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == '$' {
            match c.get(i + 1) {
                Some('(') => return true,
                Some('{') | Some('[') => param_expansion = true,
                _ => {}
            }
        } else if ch == '{' {
            param_expansion = true;
        } else if SHELL_CONTROL_CHARS.contains(ch) && ch != '(' && ch != ')' {
            return true;
        }
        i += 1;
    }
    if quote.is_some() {
        return true;
    }
    if (test_v || param_expansion) && reinterpretable {
        return true;
    }
    reinterpretable && REINTERPRETED_ARGUMENT_RE.is_match(&command)
}

/// The `command_allowlist` entry matching this exact command text or glob.
pub fn matching_permanent_allowlist_entry(ctx: &ToolCtx, command: &str) -> Option<String> {
    let command = command.trim();
    if command.is_empty() || has_allowlist_shell_operator(command) {
        return None;
    }
    let patterns = super::gate::permanent_snapshot(&ctx.home);
    let mut sorted: Vec<&String> = patterns.iter().collect();
    sorted.sort();
    sorted.into_iter().find_map(|p| {
        let p = p.trim();
        (!p.is_empty()
            && (command == p || (p.contains(['*', '?', '[']) && fnmatchcase(command, p))))
        .then(|| p.to_string())
    })
}
