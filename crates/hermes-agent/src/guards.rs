//! Text-stop guards of `finish_text_response` (`agent_runtime_helpers.py`): stall guard
//! (trailing continue-intent), degenerate-final fragments and the intent-ack continuation.

use hermes_llm::Message;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static TRAILING_CONTINUE_INTENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\blet me now\b|\bi(?:['\u{2019}])?ll now\b|\bi will now\b|\bnow i(?:['\u{2019}]ll| will)\b|\bnext[,:] i\b)[^.!?\n]{0,100}[.:\u{2026}]?\s*$").unwrap()
});
static ACK_FUTURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(i['’]ll|i will|let me|i can do that|i can help with that)\b").unwrap()
});
const ACK_ACTION_MARKERS: &[&str] = &[
    "look into",
    "look at",
    "inspect",
    "scan",
    "check",
    "analyz",
    "review",
    "explore",
    "read",
    "open",
    "run",
    "test",
    "fix",
    "debug",
    "search",
    "find",
    "walkthrough",
    "report back",
    "summarize",
];
const ACK_WORKSPACE_MARKERS: &[&str] = &[
    "directory",
    "current directory",
    "current dir",
    "cwd",
    "repo",
    "repository",
    "codebase",
    "project",
    "folder",
    "filesystem",
    "file tree",
    "files",
    "path",
];
const DEGENERATE_FINAL_MAX_CHARS: usize = 24;
const SENTENCE_TERMINALS: &[char] = &['.', '!', '?', '\u{3002}', '\u{ff01}', '\u{ff1f}'];
const DEGENERATE_LEADING_PUNCT: &str = "?!,;:)]}";

/// `trailing_continue_intent`: a short reply ending on an announced next action.
pub fn trailing_continue_intent(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.chars().count() > 400 {
        return false;
    }
    let tail: String = {
        let n = t.chars().count();
        t.chars().skip(n.saturating_sub(160)).collect()
    };
    TRAILING_CONTINUE_INTENT.is_match(&tail)
}

/// `looks_like_degenerate_final`.
pub fn looks_like_degenerate_final(text: &str, user_text: &str) -> bool {
    let t = text.trim();
    if t.is_empty()
        || t.chars().count() > DEGENERATE_FINAL_MAX_CHARS
        || t.ends_with(SENTENCE_TERMINALS)
    {
        return false;
    }
    let mut cs = t.chars();
    let first = cs.next().unwrap();
    if DEGENERATE_LEADING_PUNCT.contains(first) && cs.next().is_some_and(char::is_alphabetic) {
        return true;
    }
    if !t.chars().any(char::is_alphabetic) || t.chars().any(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    !user_text
        .chars()
        .any(|c| c.is_alphabetic() && !c.is_ascii())
}

/// `tool_results_this_turn`: tool rows after the newest user row.
pub fn tool_results_this_turn(messages: &[Message]) -> usize {
    messages
        .iter()
        .rev()
        .take_while(|m| m.role != "user")
        .filter(|m| m.role == "tool")
        .count()
}

/// `intent_ack_continuation_mode`: `off` | `codex_only` | `all`.
pub fn intent_ack_mode(setting: Option<&Value>, model: &str, api_mode: &str) -> &'static str {
    match setting {
        Some(Value::Bool(true)) => "all",
        Some(Value::Bool(false)) => "off",
        Some(Value::String(s))
            if ["true", "always", "yes", "on"].contains(&s.to_lowercase().as_str()) =>
        {
            "all"
        }
        Some(Value::String(s))
            if ["false", "never", "no", "off"].contains(&s.to_lowercase().as_str()) =>
        {
            "off"
        }
        Some(Value::Array(l)) => {
            let m = model.to_lowercase();
            if l.iter()
                .filter_map(Value::as_str)
                .any(|p| m.contains(&p.to_lowercase()))
            {
                "all"
            } else {
                "off"
            }
        }
        _ if api_mode == "codex_responses" => "codex_only",
        _ => "off",
    }
}

/// `looks_like_codex_intermediate_ack`.
// ponytail: the terse-log "pronounless action + transition cue" branch (ACP-agent launch wording)
// is not ported; the future-ack + action-marker path covers the plain planning acks.
pub fn looks_like_intermediate_ack(
    user_text: &str,
    assistant: &str,
    tool_rows_this_turn: usize,
    require_workspace: bool,
) -> bool {
    if tool_rows_this_turn > 0 {
        return false;
    }
    let a = crate::reasoning::strip_think_blocks(assistant)
        .trim()
        .to_lowercase();
    if a.is_empty() || a.chars().count() > 1200 {
        return false;
    }
    if !ACK_FUTURE.is_match(&a) || !ACK_ACTION_MARKERS.iter().any(|m| a.contains(m)) {
        return false;
    }
    if !require_workspace {
        return true;
    }
    let u = user_text.trim().to_lowercase();
    ACK_WORKSPACE_MARKERS.iter().any(|m| u.contains(m))
        || u.contains("~/")
        || u.contains('/')
        || ACK_WORKSPACE_MARKERS.iter().any(|m| a.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_guard_tail_only() {
        assert!(trailing_continue_intent(
            "Found the bug. Let me now fix the parser."
        ));
        assert!(trailing_continue_intent("Next: I'll run the tests"));
        assert!(!trailing_continue_intent(
            "I will now explain. The answer is 42."
        ));
        assert!(!trailing_continue_intent(&format!(
            "{} let me now fix it",
            "x".repeat(400)
        )));
    }

    #[test]
    fn degenerate_fragments() {
        assert!(looks_like_degenerate_final("?warming up", "hi"));
        assert!(looks_like_degenerate_final("пар", "fix the build"));
        assert!(!looks_like_degenerate_final("да", "сделай это"));
        for ok in ["42", "SQLite", "Done.", ":8080", "€12.50", "你好。"] {
            assert!(!looks_like_degenerate_final(ok, "q"), "{ok}");
        }
    }

    #[test]
    fn ack_modes_and_detection() {
        assert_eq!(intent_ack_mode(None, "gpt", "chat_completions"), "off");
        assert_eq!(
            intent_ack_mode(
                Some(&Value::String("auto".into())),
                "gpt",
                "codex_responses"
            ),
            "codex_only"
        );
        assert_eq!(
            intent_ack_mode(Some(&Value::Bool(true)), "x", "chat_completions"),
            "all"
        );
        assert!(looks_like_intermediate_ack(
            "check the repo",
            "I'll inspect the files first.",
            0,
            true
        ));
        assert!(!looks_like_intermediate_ack(
            "hello",
            "I'll inspect it.",
            0,
            true
        ));
        assert!(looks_like_intermediate_ack(
            "hello",
            "I'll inspect it.",
            0,
            false
        ));
        assert!(!looks_like_intermediate_ack(
            "check repo",
            "I'll inspect it.",
            1,
            false
        ));
    }
}
