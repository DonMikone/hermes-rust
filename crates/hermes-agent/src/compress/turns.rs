//! Row predicates shared by the compressor (`session_rules/turns.py`): handoff detection and unwrapping,
//! real/blank/synthetic user turns.

use super::text::*;
use hermes_llm::Message;
use serde_json::Value;
use std::sync::LazyLock;

pub const COMPRESSED_SUMMARY_KEY: &str = "_compressed_summary";
pub const COMPRESSED_SUMMARY_HAS_USER_TURN_KEY: &str = "_compressed_summary_has_user_turn";
pub const COMPACTION_TAIL_MARKER: &str = "_compaction_tail";
const STEER_DISPLAY_KIND: &str = "steer";
const PARAPHRASED_HANDOFF_WINDOW: usize = 400;

/// `_HISTORICAL_TASK_SECTION_RE`.
pub static HISTORICAL_TASK_SECTION_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(
        r"(?ms)^(?:## Historical Task Snapshot|## Active Task)\s*\n.*?(?=^## |\z)",
    )
    .expect("regex")
});

fn starts_with_summary_prefix(text: &str, paraphrased: bool) -> bool {
    if text.starts_with(SUMMARY_PREFIX)
        || text.starts_with(LEGACY_SUMMARY_PREFIX)
        || HISTORICAL_SUMMARY_PREFIXES
            .iter()
            .any(|p| text.starts_with(p.as_str()))
    {
        return true;
    }
    paraphrased && {
        text.strip_prefix(HANDOFF_MARKER_PREFIX)
            .is_some_and(|rest| {
                let window = head(rest, PARAPHRASED_HANDOFF_WINDOW).to_lowercase();
                ["compacted", "handoff"].iter().any(|t| window.contains(t))
                    && HISTORICAL_TASK_SECTION_RE.is_match(text).unwrap_or(false)
            })
    }
}

/// `classify_summary_content`: `Some("merged" | "standalone")` or `None`.
pub fn classify_summary_content(
    content: Option<&Value>,
    paraphrased: bool,
) -> Option<&'static str> {
    let text = content_text(content);
    let text = text.trim_start();
    if let Some((_, after)) = text.split_once(MERGED_SUMMARY_DELIMITER) {
        return starts_with_summary_prefix(after.trim_start(), paraphrased).then_some("merged");
    }
    starts_with_summary_prefix(text, paraphrased).then_some("standalone")
}

pub fn has_summary_metadata(m: &Message) -> bool {
    m.extra
        .get(COMPRESSED_SUMMARY_KEY)
        .is_some_and(hermes_core::config::truthy)
}

/// `_is_context_summary_message`. Paraphrased echoes count only for assistant output.
pub fn is_summary_message(m: &Message) -> bool {
    // ponytail: `_may_carry_paraphrased_handoff` narrowed to role=assistant.
    has_summary_metadata(m)
        || classify_summary_content(m.content.as_ref(), m.role == "assistant").is_some()
}

/// `_is_blank_user_turn`.
pub fn is_blank_user_turn(m: &Message) -> bool {
    if m.role != "user" || is_summary_message(m) {
        return false;
    }
    match &m.content {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Array(parts)) => parts.iter().all(|p| match p {
            Value::String(s) => s.trim().is_empty(),
            Value::Object(o) => {
                matches!(
                    o.get("type").and_then(Value::as_str),
                    Some("text" | "input_text")
                ) && o
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.trim().is_empty())
            }
            _ => false,
        }),
        _ => false,
    }
}

/// `_is_actionable_user_turn`.
pub fn is_actionable_user_turn(m: &Message) -> bool {
    if m.role != "user" {
        return false;
    }
    let kind = m
        .extra
        .get("display_kind")
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty());
    if kind.is_some_and(|k| k != STEER_DISPLAY_KIND) || is_summary_message(m) {
        return false;
    }
    !is_blank_user_turn(m)
}

/// `_is_synthetic_compression_user_turn`.
pub fn is_synthetic_user_turn(m: &Message) -> bool {
    if m.role != "user" {
        return false;
    }
    if is_summary_message(m) {
        return true;
    }
    let text = text_of(m);
    let text = text.trim();
    SYNTHETIC_USER_TEXTS.iter().any(|t| t == text)
        || text.starts_with(BACKGROUND_PROCESS_NOTIFICATION_PREFIX)
        || text.starts_with(&format!("{TODO_INJECTION_HEADER}\n"))
        || text.starts_with(LENGTH_CONTINUATION_DROPPED_TOOLS_PREFIX)
}

/// `_is_real_user_turn`.
pub fn is_real_user_turn(m: &Message) -> bool {
    is_actionable_user_turn(m) && !is_synthetic_user_turn(m)
}

const SCAFFOLDING_FLAGS: [&str; 5] = [
    "_todo_snapshot_synthetic",
    "_empty_recovery_synthetic",
    "_verification_stop_synthetic",
    "_pre_verify_synthetic",
    "_dropped_toolcall_nudge",
];
const SCAFFOLDING_PREFIXES: [&str; 5] = [
    "[System: Your previous response was truncated",
    "[System: The previous response was cut off",
    "[System: Your previous tool call",
    "[Your active task list was preserved across context compression]",
    "[IMPORTANT: Background process ",
];

/// `is_user_role_scaffolding`.
pub fn is_user_role_scaffolding(m: &Message) -> bool {
    SCAFFOLDING_FLAGS
        .iter()
        .any(|f| m.extra.get(*f).is_some_and(hermes_core::config::truthy))
        || SCAFFOLDING_PREFIXES
            .iter()
            .any(|p| text_of(m).trim().starts_with(p))
}

/// `_is_real_user_message` (conversation_compression): real turn and no scaffolding flag.
pub fn is_real_user_message(m: &Message) -> bool {
    is_real_user_turn(m) && !is_user_role_scaffolding(m)
}

pub fn is_continuation_marker(m: &Message) -> bool {
    m.role == "user" && {
        let t = text_of(m);
        let t = t.trim();
        t == COMPRESSION_CONTINUATION_USER_CONTENT
            || t == LEGACY_COMPRESSION_CONTINUATION_USER_CONTENT
    }
}

fn part_text(p: &Value) -> Option<&str> {
    match p {
        Value::String(s) => Some(s),
        Value::Object(o) => o.get("text").and_then(Value::as_str),
        _ => None,
    }
}

fn with_part_text(p: &Value, text: &str) -> Value {
    match p {
        Value::Object(o) => {
            let mut o = o.clone();
            o.insert("text".into(), Value::String(text.into()));
            Value::Object(o)
        }
        _ => Value::String(text.into()),
    }
}

/// `_strip_context_summary_handoff_message`: copy for ordinary rows, the unwrapped prior-tail content for
/// merged handoffs, `None` for standalone handoffs.
pub fn strip_handoff(m: &Message) -> Option<Message> {
    if !is_summary_message(m) {
        return Some(m.clone());
    }
    let unwrapped = |content: Value| {
        let mut u = m.clone();
        u.content = Some(content);
        u.extra.remove(COMPRESSED_SUMMARY_KEY);
        Some(u)
    };
    match &m.content {
        Some(Value::String(content)) => {
            let prior = if let Some((before, _)) = content.split_once(MERGED_SUMMARY_DELIMITER) {
                let p = before.trim();
                p.strip_prefix(MERGED_PRIOR_CONTEXT_HEADER)
                    .map_or(p, str::trim_start)
            } else if let Some((_, after)) = content.split_once(SUMMARY_END_MARKER) {
                after.trim_start()
            } else {
                ""
            };
            if prior.is_empty() {
                None
            } else {
                unwrapped(Value::String(prior.into()))
            }
        }
        Some(Value::Array(content)) => {
            let mut prior: Vec<Value> = Vec::new();
            let mut found = false;
            for item in content {
                if let Some(text) = part_text(item)
                    && let Some((before, _)) = text.split_once(MERGED_SUMMARY_DELIMITER)
                {
                    if !before.trim().is_empty() {
                        prior.push(with_part_text(item, before));
                    }
                    found = true;
                    break;
                }
                prior.push(item.clone());
            }
            if !found {
                for (i, item) in content.iter().enumerate() {
                    if let Some(text) = part_text(item)
                        && let Some((_, after)) = text.split_once(SUMMARY_END_MARKER)
                    {
                        let rest = after.trim_start();
                        let mut blocks = Vec::new();
                        if !rest.is_empty() {
                            blocks.push(with_part_text(item, rest));
                        }
                        blocks.extend(content[i + 1..].iter().cloned());
                        return if blocks.is_empty() {
                            None
                        } else {
                            unwrapped(Value::Array(blocks))
                        };
                    }
                }
                return None;
            }
            if let Some(i) = prior.iter().position(|p| {
                part_text(p)
                    .is_some_and(|t| t.trim_start().starts_with(MERGED_PRIOR_CONTEXT_HEADER))
            }) {
                let leading = part_text(&prior[i]).unwrap_or_default().trim_start()
                    [MERGED_PRIOR_CONTEXT_HEADER.len()..]
                    .trim_start()
                    .to_string();
                if leading.is_empty() {
                    prior.remove(i);
                } else {
                    prior[i] = with_part_text(&prior[i], &leading);
                }
            }
            if prior.is_empty() {
                None
            } else {
                unwrapped(Value::Array(prior))
            }
        }
        _ => None,
    }
}

/// `_strip_summary_prefix`: the summary body without any prefix, merged prior tail or end marker.
pub fn strip_summary_prefix(summary: &str) -> String {
    let mut text = summary.trim();
    if let Some((_, after)) = text.split_once(MERGED_SUMMARY_DELIMITER) {
        text = after.trim();
    }
    let prefixes = [SUMMARY_PREFIX, LEGACY_SUMMARY_PREFIX]
        .into_iter()
        .chain(HISTORICAL_SUMMARY_PREFIXES.iter().map(String::as_str))
        .chain([HANDOFF_MARKER_PREFIX]);
    for p in prefixes {
        if let Some(rest) = text.strip_prefix(p) {
            text = rest.trim_start();
            break;
        }
    }
    if let Some(i) = text.find(SUMMARY_END_MARKER) {
        text = text[..i].trim_end();
    }
    text.to_string()
}

/// `_with_summary_prefix`.
pub fn with_summary_prefix(summary: &str) -> String {
    let body = strip_summary_prefix(summary);
    if body.is_empty() {
        SUMMARY_PREFIX.to_string()
    } else {
        format!("{SUMMARY_PREFIX}\n{body}")
    }
}

/// `_transcript_has_real_user_turn`.
pub fn has_real_user_turn(msgs: &[Message]) -> bool {
    msgs.iter()
        .any(|m| m.role == "user" && !is_synthetic_user_turn(m))
}

/// `_template_visible_role`: user/assistant rows a chat template alternates on (tool rows and
/// assistant tool-call rows are exempt; system counts as itself).
pub fn template_visible_role(m: &Message) -> Option<&str> {
    match m.role.as_str() {
        "tool" => None,
        "assistant" if has_tool_calls(m) => None,
        r => Some(r),
    }
}

pub fn last_template_visible_role(msgs: &[Message]) -> Option<&str> {
    msgs.iter().rev().find_map(template_visible_role)
}
